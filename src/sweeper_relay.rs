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
//!   used by something else for 64 blocks, it is closed `review` (`INV-9` is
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
//! - **Reverts.** A simulated revert, or a mined one while the nonce is still
//!   unused, backs that part off on its own: 1 minute, doubling to 60. A mined
//!   revert after someone else used the nonce is a lost race, not counted. The
//!   fifth revert raises `relay_failing`, then hourly while the part stays
//!   attested and backed off for reverts. A failed relay never fails the
//!   deposit.
//!
//! **In memory.** Each part's revert count and backoff, as the attestation
//! schedule is: a restart forgets them, so a part that still reverts is
//! simulated once more (no gas) and counts from zero again.

use super::{Sweeper, GONE_BLOCKS_TO_REVIEW, REPRICE_AFTER_PASSES};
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
use anyhow::{anyhow, Result};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use tracing::{debug, error, info, warn};

/// The relayer's derivation index on the faucet mnemonic (`REQ-KY-5`).
pub const RELAYER_INDEX: u32 = 1;
/// The first backoff after a revert; each further revert doubles it...
pub(crate) const BACKOFF_FIRST_SECS: u64 = 60;
/// ...up to this.
pub(crate) const BACKOFF_MAX_SECS: u64 = 60 * 60;
/// The revert that raises `relay_failing`.
pub(crate) const RELAY_FAILING_AFTER: u32 = 5;
/// `relay_failing` is raised again this often while the part keeps failing.
const RELAY_FAILING_REPEAT_SECS: u64 = 60 * 60;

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

/// What the relay loop remembers per part. In memory only.
#[derive(Default)]
pub(super) struct RelayMemory {
    parts: HashMap<i64, PartBackoff>,
    /// Intents already logged as lost to another relayer.
    lost: HashSet<i64>,
}

#[derive(Clone, Copy, Default)]
struct PartBackoff {
    reverts: u32,
    /// Unix seconds before which the part is not relayed again.
    retry_at: u64,
    /// When `relay_failing` was last raised for it.
    alerted_at: Option<u64>,
}

/// The backoff after `reverts` reverts: 1 minute, doubling, at most 60.
pub(crate) fn backoff_secs(reverts: u32) -> u64 {
    let doublings = reverts.saturating_sub(1).min(16);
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
    /// The simulation reverted: the intent is closed, the part backed off.
    Dropped,
    /// Something to wait for (gas, a transport error): the intent stays open,
    /// unsigned, and the first signature is tried again next pass.
    Waiting,
}

fn is_revert(e: &TransportError) -> bool {
    matches!(e, RpcError::ErrorResp(p)
        if p.code == 3 || p.message.to_ascii_lowercase().contains("revert"))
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
        if let Some(intent) = open {
            match self.resolve_relay(relayer, &intent).await? {
                Step::Open => return Ok(()),
                Step::Closed => {}
            }
        }
        self.start_relay(relayer, &parts).await
    }

    /// Takes the oldest ready part, records its intent and signs it. A part
    /// whose simulation reverts is backed off and the next one is tried.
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
            if self.relay_nonce_used(part).await? {
                // Someone relayed it: the mint lookup settles it.
                continue;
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

    /// The first signature of an intent: simulated first, never signed if it
    /// would revert.
    async fn first_signature(&self, relayer: &Relayer, id: i64, part: &CctpPart) -> Result<First> {
        let (message, attestation) = stored_message(part)?;
        let to = Address::from_str(&part.params.message_transmitter)?;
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
            if !is_revert(&e) {
                warn!(
                    "[{}] simulating the relay of part {} failed in transport; trying again next pass: {e}",
                    self.chain.name, part.part_index
                );
                return Ok(First::Waiting);
            }
            self.db
                .blocking(move |db| db.close_cctp_relay_intent(id, "dropped"))
                .await?;
            self.note_relay_revert(part, &format!("simulation reverted: {e}"), None);
            return Ok(First::Dropped);
        }
        let estimated = match self.provider.estimate_gas(&call).await {
            Ok(g) => g,
            Err(e) => {
                warn!(
                    "[{}] estimating the relay of part {} failed; trying again next pass: {e}",
                    self.chain.name, part.part_index
                );
                return Ok(First::Waiting);
            }
        };
        let gas_limit = estimated + estimated / 5;
        let fees = self.provider.estimate_eip1559_fees(None).await?;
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
        let hash = self
            .sign_store_broadcast_relay(relayer, id, nonce, request)
            .await?;
        info!(
            "[{}] relaying part {} of deposit {} (from {}) as {hash}, relayer {relayer_str} nonce {nonce}",
            self.chain.name, part.part_index, part.deposit_key, part.chain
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

    /// Signs, stores the signed bytes on the intent, then broadcasts.
    async fn sign_store_broadcast_relay(
        &self,
        relayer: &Relayer,
        id: i64,
        nonce: u64,
        request: TransactionRequest,
    ) -> Result<String> {
        let max_fee = request.max_fee_per_gas.unwrap_or_default();
        let max_priority = request.max_priority_fee_per_gas.unwrap_or_default();
        let envelope = request
            .build(&relayer.wallet)
            .await
            .map_err(|e| anyhow!("failed to sign the relay: {e}"))?;
        let tx = IntentTx {
            hash: envelope.tx_hash().to_string(),
            raw: alloy::primitives::hex::encode_prefixed(envelope.encoded_2718()),
            max_fee: max_fee.to_string(),
            max_priority: max_priority.to_string(),
        };
        {
            let tx = tx.clone();
            self.db
                .blocking(move |db| db.set_cctp_relay_intent_signed(id, nonce, &tx))
                .await?;
        }
        self.broadcast(&tx).await;
        Ok(tx.hash)
    }

    /// `usedNonces(nonce)` on the part's own transmitter, at the latest block.
    async fn relay_nonce_used(&self, part: &CctpPart) -> Result<bool> {
        let att = part
            .attestation
            .as_ref()
            .ok_or_else(|| anyhow!("part {} has no attestation", part.id))?;
        let call = IMessageTransmitterV2::usedNoncesCall {
            nonce: B256::from_str(&att.nonce)?,
        };
        let request = TransactionRequest::default()
            .with_to(Address::from_str(&part.params.message_transmitter)?)
            .with_input(call.abi_encode());
        let out = self
            .provider
            .call(&request)
            .await
            .map_err(|e| anyhow!("usedNonces read on {}: {e}", self.chain.name))?;
        let used = IMessageTransmitterV2::usedNoncesCall::abi_decode_returns(&out, true)
            .map_err(|e| anyhow!("usedNonces answer on {}: {e}", self.chain.name))?
            ._0;
        Ok(!used.is_zero())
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
        self.db
            .blocking(move |db| db.close_cctp_relay_intent(id, "failed"))
            .await?;
        // A receipt carries no reason: read the nonce again.
        match self.relay_nonce_used(part).await {
            Ok(true) => info!(
                "[{}] relay {} of part {} of deposit {} reverted after another relayer used its nonce; the part settles from that mint",
                self.chain.name, tx.hash, part.part_index, part.deposit_key
            ),
            Ok(false) => {
                self.note_relay_revert(part, &format!("relay {} reverted", tx.hash), Some(&tx.hash))
            }
            Err(e) => {
                warn!(
                    "[{}] relay {} of part {} reverted and usedNonces is unread ({e:#}); counted as a revert",
                    self.chain.name, tx.hash, part.part_index
                );
                self.note_relay_revert(part, &format!("relay {} reverted", tx.hash), Some(&tx.hash));
            }
        }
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
            // Recorded, never signed: its first signature may still be made,
            // with the same checks before it as a new one.
            let head = self.provider.get_block_number().await?;
            let ready = part.state == PartState::Attested
                && part
                    .attestation
                    .as_ref()
                    .is_some_and(|a| !expired(a.expiration_block, head))
                && !self.relay_nonce_used(&part).await?;
            if !ready {
                self.db
                    .blocking(move |db| db.close_cctp_relay_intent(id, "dropped"))
                    .await?;
                return Ok(Step::Closed);
            }
            return Ok(match self.first_signature(relayer, id, &part).await? {
                First::Dropped => Step::Closed,
                First::Signed | First::Waiting => Step::Open,
            });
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
            if block.saturating_sub(first) >= GONE_BLOCKS_TO_REVIEW {
                error!(
                    "[{}] relay intent {} (part {} of deposit {}): relayer {} nonce {nonce} was used by a transaction that is not one of ours (INV-9); closed for review",
                    self.chain.name,
                    intent.id,
                    part.part_index,
                    part.deposit_key,
                    relayer.address()
                );
                self.db
                    .blocking(move |db| db.close_cctp_relay_intent(id, "review"))
                    .await?;
                return Ok(Step::Closed);
            }
            return Ok(Step::Open);
        }

        // Not mined and the nonce is free. REQ-SW-18: `usedNonces` and the
        // expiry are read before any rebroadcast or re-sign.
        let used = self.relay_nonce_used(&part).await?;
        if used {
            if self.relay_memory.lock().unwrap().lost.insert(id) {
                info!(
                    "[{}] part {} of deposit {} was relayed by someone else; relay intent {} is left to be mined and revert",
                    self.chain.name, part.part_index, part.deposit_key, intent.id
                );
            }
            self.resend_relay(relayer, intent, &newest).await?;
            return Ok(Step::Open);
        }
        let signed = signed_tx(&newest)?;
        let signed_call =
            IMessageTransmitterV2::receiveMessageCall::abi_decode(&signed.input, true)
                .map_err(|e| anyhow!("stored relay {} is not receiveMessage: {e}", newest.hash))?;
        let head = self.provider.get_block_number().await?;
        if part.state == PartState::Attested {
            let att = part
                .attestation
                .as_ref()
                .ok_or_else(|| anyhow!("attested part {} has no attestation", part.id))?;
            let (message, attestation) = stored_message(&part)?;
            let changed =
                (&message, &attestation) != (&signed_call.message, &signed_call.attestation);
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
        self.resend_relay(relayer, intent, &newest).await?;
        Ok(Step::Open)
    }

    /// `REQ-SW-13` for an unmined relay with its nonce free: the newest bytes
    /// again, or a repricing after 10 waiting passes when the estimate is above
    /// them.
    async fn resend_relay(
        &self,
        relayer: &Relayer,
        intent: &RelayIntent,
        newest: &IntentTx,
    ) -> Result<()> {
        let id = intent.id;
        let passes = self
            .db
            .blocking(move |db| db.bump_cctp_relay_intent_passes(id))
            .await?;
        let estimate = self.provider.estimate_eip1559_fees(None).await?;
        let held_fee: u128 = newest.max_fee.parse().unwrap_or(0);
        let signed = signed_tx(newest)?;
        if passes >= REPRICE_AFTER_PASSES && held_fee < estimate.max_fee_per_gas {
            return self
                .resign_relay(relayer, intent, &signed, signed.input.clone())
                .await;
        }
        if let Some(err) = self.broadcast(newest).await {
            if err.to_lowercase().contains("insufficient funds") {
                let relayer_str = relayer.address().to_string();
                self.ensure_gas(
                    &relayer_str,
                    relayer.address(),
                    signed.gas_limit,
                    signed.max_fee_per_gas,
                )
                .await?;
                self.broadcast(newest).await;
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
        let hash = self
            .sign_store_broadcast_relay(relayer, intent.id, old.nonce, request)
            .await?;
        info!(
            "[{}] relay intent {} re-signed at nonce {} as {hash} (max fee {} -> {max_fee})",
            self.chain.name, intent.id, old.nonce, old.max_fee_per_gas
        );
        Ok(())
    }

    /// Counts a revert of a part's relay, backs it off, and raises
    /// `relay_failing` from the fifth.
    fn note_relay_revert(&self, part: &CctpPart, why: &str, tx: Option<&str>) {
        let now = self.now_secs();
        let (reverts, retry_at) = {
            let mut m = self.relay_memory.lock().unwrap();
            let b = m.parts.entry(part.id).or_default();
            b.reverts = b.reverts.saturating_add(1);
            b.retry_at = now + backoff_secs(b.reverts);
            (b.reverts, b.retry_at)
        };
        warn!(
            "[{}] relay of part {} of deposit {} (from {}) reverted ({why}); revert {reverts}, retried in {}s",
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
        let reverts = {
            let mut m = self.relay_memory.lock().unwrap();
            let Some(b) = m.parts.get_mut(&part.id) else {
                return;
            };
            if b.reverts < RELAY_FAILING_AFTER
                || b.alerted_at
                    .is_some_and(|t| now < t + RELAY_FAILING_REPEAT_SECS)
            {
                return;
            }
            b.alerted_at = Some(now);
            b.reverts
        };
        error!(
            "EVMHOT_ALERT kind=relay_failing network={} deposit={}:{} tx={} part {} reverted {reverts} times on {}; backed off",
            self.chain.name,
            part.chain,
            part.deposit_key,
            tx.unwrap_or("-"),
            part.part_index,
            self.chain.name
        );
    }

    /// Test-only: the revert count of a part's relay.
    #[cfg(test)]
    pub(crate) fn relay_reverts(&self, part_id: i64) -> u32 {
        self.relay_memory
            .lock()
            .unwrap()
            .parts
            .get(&part_id)
            .map_or(0, |b| b.reverts)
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
