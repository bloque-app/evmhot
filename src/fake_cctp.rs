//! A fake CCTP V2 world for tests (F-005, T-005-03): two fake chains, each
//! with a USDC-like token, a `TokenMessengerV2`, a `MessageTransmitterV2` and
//! a `TokenMinterV2`, behind a JSON-RPC responder, plus an in-process stand-in
//! for Circle's attestation API. It is a sibling of `fake_chain.rs`, not an
//! extension: that module is a randomised mempool for the sweep-sending
//! property test, and has no logs, code, contracts or reorganisations. This one
//! is deterministic and models what the CCTP paths of `plan.md` need:
//!
//! - **Blocks.** Transactions wait in a pool; `mine()` includes every one that
//!   is next in its sender's nonce order, in submission order, in one block.
//!   Each block keeps the state before it, so `reorg(depth, mode)` can remove
//!   blocks and either drop their transactions (a burn or a mint that vanishes)
//!   or put them back to be mined again, run again against the state of that
//!   moment: a receipt that was a revert can become a success. A rebuilt block
//!   has a new hash. Gas is not charged and native balances only answer
//!   `eth_getBalance`.
//! - **Token.** `approve`, `allowance`, `transfer`, `transferFrom`
//!   (the allowance decrements even when it is the maximum, as USDC's does,
//!   UNVERIFIED), `Transfer`/`Approval`/`Mint`/`Burn` logs.
//! - **`depositForBurn`.** Pulls the tokens by allowance into the minter,
//!   burns them, emits (in this order): `Transfer(from -> minter)`, `Burn`,
//!   `Transfer(minter -> 0x0)`, the transmitter's `MessageSent(message)` with
//!   the V2 layout (nonce and `finalityThresholdExecuted` zero; burn body's
//!   `feeExecuted` and `expirationBlock` zero), and `DepositForBurn`.
//! - **`receiveMessage`.** Checks the fake attestation, the destination
//!   domain and caller, the version, `usedNonces[nonce]`, the remote
//!   messenger, the finality, the burn body's expiry and fees; marks the
//!   nonce; mints `amount - fee` to the recipient (`Mint`,
//!   `Transfer(0x0 -> recipient)`, then the same for the fee recipient when
//!   the fee is above zero), emits `MintAndWithdraw`, then `MessageReceived`
//!   last. A fake batch contract relays several messages in one transaction.
//! - **Reads** the pre-burn checks use: `localDomain`, `localMinter`,
//!   `localMessageTransmitter`, `remoteTokenMessengers`, `minFee`,
//!   `getMinFeeAmount` (can be made to revert), `burnLimitsPerMessage`,
//!   `getLocalToken`, `usedNonces`, `eth_getCode`.
//! - **Attestation.** `fake_attestation(message)` is the hash of the message,
//!   so a changed message (a re-attested expiry) needs a new attestation. The
//!   chain accepts nothing else. `IrisStub` plays Circle's API over two chains.
//!
//! **Where the layouts come from:** see `cctp_abi.rs`. What is invented here
//! rather than taken from Circle's sources is marked `INVENTED` or
//! `UNVERIFIED`.

use alloy::consensus::TxEnvelope;
use alloy::eips::eip2718::Decodable2718;
use alloy::primitives::{keccak256, Address, Bytes, TxKind, B256, U256};
use alloy::sol_types::{SolCall, SolEvent, SolValue};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::attestation::{
    parse_messages_response, parse_reattest_response, AttestationApi, AttestationError,
    MessagesAnswer, ReattestResponse,
};
use crate::cctp_abi::{
    address_to_bytes32, bytes32_to_address, BurnMessageV2, IErc20, IMessageTransmitterV2,
    ITokenMessengerV2, ITokenMinterV2, MessageV2, BURN_BODY_VERSION, FINALITY_THRESHOLD_FINALIZED,
    MESSAGE_VERSION, MIN_FEE_MULTIPLIER, TOKEN_MESSENGER_MIN_FINALITY_THRESHOLD,
};

alloy::sol! {
    /// INVENTED: a batch relayer, since the fake has no multicall. All or
    /// nothing, as a plain multicall is.
    interface IBatchRelayer {
        function relayAll(bytes[] messages, bytes[] attestations);
    }
}

pub const SOURCE_DOMAIN: u32 = 6;
pub const DEST_DOMAIN: u32 = 7;
/// The fake contracts' code: any non-empty bytes, so `eth_getCode` shows a contract.
const CONTRACT_CODE: &[u8] = &[0x60, 0x80, 0x60, 0x40, 0x52];

/// What an EIP-7702 delegation leaves at an address: `0xef0100 || address`.
pub fn designator_7702(delegate: Address) -> Bytes {
    let mut v = vec![0xef, 0x01, 0x00];
    v.extend_from_slice(delegate.as_slice());
    Bytes::from(v)
}

/// The fake attester's signature over a message: its hash. A changed message
/// (new nonce, new expiry) therefore needs a new attestation.
pub fn fake_attestation(message: &[u8]) -> Bytes {
    let mut data = b"fake-attestation".to_vec();
    data.extend_from_slice(message);
    Bytes::copy_from_slice(keccak256(&data).as_slice())
}

#[derive(Clone, Debug)]
pub struct Deployment {
    pub token: Address,
    pub messenger: Address,
    pub transmitter: Address,
    pub minter: Address,
    pub batch_relayer: Address,
    pub fee_recipient: Address,
}

impl Deployment {
    /// Fixture addresses, made up (not Circle's).
    pub fn fixture(tag: u8) -> Self {
        let a = |n: u8| Address::repeat_byte(0xc0 + n) ^ Address::repeat_byte(tag);
        Self {
            token: a(1),
            messenger: a(2),
            transmitter: a(3),
            minter: a(4),
            batch_relayer: a(5),
            fee_recipient: a(6),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
}

impl RawLog {
    pub fn of<E: SolEvent>(address: Address, ev: &E) -> Self {
        let d = ev.encode_log_data();
        Self {
            address,
            topics: d.topics().to_vec(),
            data: d.data.clone(),
        }
    }

    pub fn decode<E: SolEvent>(&self) -> Option<E> {
        if self.topics.first() != Some(&E::SIGNATURE_HASH) {
            return None;
        }
        E::decode_raw_log(self.topics.iter().copied(), &self.data, true).ok()
    }
}

#[derive(Clone, Default)]
struct State {
    nonces: HashMap<Address, u64>,
    bal: HashMap<Address, U256>,
    allowance: HashMap<(Address, Address), U256>,
    supply: U256,
    /// `usedNonces`, with the transaction that set each.
    used_nonces: HashMap<B256, B256>,
    native: HashMap<Address, U256>,
}

#[derive(Clone, Debug)]
struct Pending {
    hash: B256,
    from: Address,
    to: Address,
    nonce: u64,
    input: Bytes,
    max_fee: u128,
    prio: u128,
}

#[derive(Clone, Debug)]
struct TxRecord {
    tx: Pending,
    success: bool,
    revert: Option<String>,
    logs: Vec<RawLog>,
    /// Index of this transaction's first log in its block.
    log_base: u64,
}

struct Block {
    number: u64,
    hash: B256,
    parent_hash: B256,
    state_before: State,
    txs: Vec<TxRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReorgMode {
    /// The removed transactions are gone, as if never sent.
    Drop,
    /// They go back to the pool, to be mined again (and run again).
    Requeue,
}

pub struct CctpChain {
    pub chain_id: u64,
    pub local_domain: u32,
    pub dep: Deployment,
    /// Seconds between the timestamps of blocks (2 by default).
    pub secs_per_block: u64,
    blocks: Vec<Block>,
    state: State,
    pending: Vec<Pending>,
    salt: u64,
    code: HashMap<Address, Bytes>,
    remote_messengers: HashMap<u32, B256>,
    burn_limits: HashMap<Address, U256>,
    remote_tokens: HashMap<(u32, B256), Address>,
    /// `minFee`, in 1e-7 of the amount; 0 is no fee.
    pub min_fee: U256,
    /// Every `depositForBurn` reverts.
    pub burn_reverts: bool,
    /// The `getMinFeeAmount` read reverts (a messenger without a fee switch).
    /// `depositForBurn` does not call it, so burns are unaffected.
    pub min_fee_reverts: bool,
    /// Every `receiveMessage` reverts.
    pub receive_reverts_all: bool,
    /// `receiveMessage` reverts for these nonces only.
    pub receive_reverts_nonces: HashSet<B256>,
    /// `receiveMessage` calls of a nonce answered with a JSON-RPC error
    /// instead of running, per method (`eth_call`, `eth_estimateGas`): a node
    /// that says "out of gas" or "gas required exceeds allowance".
    pub receive_call_errors: HashMap<(String, B256), (i64, String)>,
    /// The base fee and the priority fee `eth_feeHistory` reports (1 gwei each).
    pub base_fee: u128,
    pub priority_fee: u128,
    /// `send_raw` mines a block with the transaction at once.
    pub auto_mine: bool,
    /// `approve` succeeds (with its `Approval` log) but leaves the allowance
    /// as it was: a token that does not keep what it is given.
    pub approve_noop: bool,
}

pub type SharedCctp = Arc<Mutex<CctpChain>>;

type Revert = String;

fn sel_is<C: SolCall>(input: &[u8]) -> bool {
    input.len() >= 4 && input[..4] == C::SELECTOR
}

fn tx_hash_of(chain_id: u64, from: Address, nonce: u64, to: Address, input: &[u8]) -> B256 {
    let mut d = b"fake-cctp-tx".to_vec();
    d.extend_from_slice(&chain_id.to_be_bytes());
    d.extend_from_slice(from.as_slice());
    d.extend_from_slice(&nonce.to_be_bytes());
    d.extend_from_slice(to.as_slice());
    d.extend_from_slice(input);
    keccak256(&d)
}

impl CctpChain {
    pub fn new(chain_id: u64, local_domain: u32, dep: Deployment) -> Self {
        let genesis = Block {
            number: 100,
            hash: keccak256(format!("genesis-{chain_id}")),
            parent_hash: B256::ZERO,
            state_before: State::default(),
            txs: vec![],
        };
        let mut code = HashMap::new();
        for a in [
            dep.token,
            dep.messenger,
            dep.transmitter,
            dep.minter,
            dep.batch_relayer,
        ] {
            code.insert(a, Bytes::from_static(CONTRACT_CODE));
        }
        Self {
            chain_id,
            local_domain,
            dep,
            secs_per_block: 2,
            blocks: vec![genesis],
            state: State::default(),
            pending: vec![],
            salt: 0,
            code,
            remote_messengers: HashMap::new(),
            burn_limits: HashMap::new(),
            remote_tokens: HashMap::new(),
            min_fee: U256::ZERO,
            burn_reverts: false,
            min_fee_reverts: false,
            receive_reverts_all: false,
            receive_reverts_nonces: HashSet::new(),
            receive_call_errors: HashMap::new(),
            base_fee: 1_000_000_000,
            priority_fee: 1_000_000_000,
            auto_mine: false,
            approve_noop: false,
        }
    }

    /// Base (domain 6) and Polygon (domain 7), wired to each other: remote
    /// messengers, the token mapping both ways, a burn limit of 10,000,000
    /// USDC (6 decimals) per message.
    pub fn pair() -> (Self, Self) {
        let mut src = Self::new(8453, SOURCE_DOMAIN, Deployment::fixture(0x00));
        let mut dst = Self::new(137, DEST_DOMAIN, Deployment::fixture(0x0f));
        let limit = U256::from(10_000_000u64) * U256::from(1_000_000u64);
        src.burn_limits.insert(src.dep.token, limit);
        dst.burn_limits.insert(dst.dep.token, limit);
        src.remote_messengers
            .insert(DEST_DOMAIN, address_to_bytes32(dst.dep.messenger));
        dst.remote_messengers
            .insert(SOURCE_DOMAIN, address_to_bytes32(src.dep.messenger));
        // On the destination: (source domain, source token) -> destination token.
        dst.remote_tokens.insert(
            (SOURCE_DOMAIN, address_to_bytes32(src.dep.token)),
            dst.dep.token,
        );
        src.remote_tokens.insert(
            (DEST_DOMAIN, address_to_bytes32(dst.dep.token)),
            src.dep.token,
        );
        (src, dst)
    }

    pub fn share(self) -> SharedCctp {
        Arc::new(Mutex::new(self))
    }

    // ----- setup, applied to every snapshot so a reorganisation keeps it -----

    fn everywhere(&mut self, f: impl Fn(&mut State)) {
        f(&mut self.state);
        for b in &mut self.blocks {
            f(&mut b.state_before);
        }
    }

    pub fn fund_token(&mut self, to: Address, amount: u128) {
        let amount = U256::from(amount);
        self.everywhere(|s| {
            *s.bal.entry(to).or_default() += amount;
            s.supply += amount;
        });
    }

    pub fn fund_native(&mut self, to: Address, amount: u128) {
        let amount = U256::from(amount);
        self.everywhere(|s| *s.native.entry(to).or_default() += amount);
    }

    /// Code at an address (the sender checks): none is `Bytes::new()`.
    pub fn set_code(&mut self, a: Address, code: Bytes) {
        self.code.insert(a, code);
    }

    /// An allowance already on chain (an earlier approval, or one to a
    /// messenger the configuration no longer names). For the sweeper's tests.
    pub fn set_allowance(&mut self, owner: Address, spender: Address, value: U256) {
        self.everywhere(|s| {
            s.allowance.insert((owner, spender), value);
        });
    }

    /// Rewrites a mined transaction's logs, so its receipt shows something
    /// other than what ran (a contract that emits differently from its
    /// source, say). For the sweeper's receipt-check tests. False when the
    /// transaction is not mined.
    pub fn tamper_logs(&mut self, hash: B256, f: impl FnOnce(&mut Vec<RawLog>)) -> bool {
        for b in &mut self.blocks {
            if let Some(t) = b.txs.iter_mut().find(|t| t.tx.hash == hash) {
                f(&mut t.logs);
                return true;
            }
        }
        false
    }

    pub fn set_burn_limit(&mut self, token: Address, limit: U256) {
        self.burn_limits.insert(token, limit);
    }

    pub fn set_remote_token(&mut self, domain: u32, remote: Address, local: Address) {
        self.remote_tokens
            .insert((domain, address_to_bytes32(remote)), local);
    }

    pub fn set_remote_messenger(&mut self, domain: u32, messenger: Address) {
        self.remote_messengers
            .insert(domain, address_to_bytes32(messenger));
    }

    // ----- reads -----

    pub fn head(&self) -> u64 {
        self.blocks.last().unwrap().number
    }

    pub fn head_hash(&self) -> B256 {
        self.blocks.last().unwrap().hash
    }

    pub fn token_balance(&self, a: Address) -> U256 {
        self.state.bal.get(&a).copied().unwrap_or_default()
    }

    pub fn token_allowance(&self, owner: Address, spender: Address) -> U256 {
        self.state
            .allowance
            .get(&(owner, spender))
            .copied()
            .unwrap_or_default()
    }

    pub fn token_supply(&self) -> U256 {
        self.state.supply
    }

    pub fn nonce_of(&self, a: Address) -> u64 {
        self.state.nonces.get(&a).copied().unwrap_or(0)
    }

    pub fn used_nonce(&self, nonce: B256) -> bool {
        self.state.used_nonces.contains_key(&nonce)
    }

    /// The transaction that marked `nonce` used, while it is on the chain.
    pub fn mint_tx(&self, nonce: B256) -> Option<B256> {
        self.state.used_nonces.get(&nonce).copied()
    }

    fn find_tx(&self, hash: B256) -> Option<(&Block, usize)> {
        self.blocks
            .iter()
            .find_map(|b| b.txs.iter().position(|t| t.tx.hash == hash).map(|i| (b, i)))
    }

    pub fn is_mined(&self, hash: B256) -> bool {
        self.find_tx(hash).is_some()
    }

    pub fn tx_success(&self, hash: B256) -> Option<bool> {
        self.find_tx(hash).map(|(b, i)| b.txs[i].success)
    }

    pub fn tx_block(&self, hash: B256) -> Option<(u64, B256)> {
        self.find_tx(hash).map(|(b, _)| (b.number, b.hash))
    }

    pub fn tx_revert_reason(&self, hash: B256) -> Option<String> {
        self.find_tx(hash)
            .and_then(|(b, i)| b.txs[i].revert.clone())
    }

    pub fn tx_logs(&self, hash: B256) -> Option<Vec<RawLog>> {
        self.find_tx(hash).map(|(b, i)| b.txs[i].logs.clone())
    }

    /// The raw messages a successful transaction sent (`MessageSent`).
    pub fn messages_sent(&self, hash: B256) -> Vec<Vec<u8>> {
        match self.find_tx(hash) {
            Some((b, i)) if b.txs[i].success => b.txs[i]
                .logs
                .iter()
                .filter(|l| l.address == self.dep.transmitter)
                .filter_map(|l| l.decode::<IMessageTransmitterV2::MessageSent>())
                .map(|e| e.message.to_vec())
                .collect(),
            _ => vec![],
        }
    }

    fn pending_nonce(&self, a: Address) -> u64 {
        let mut n = self.nonce_of(a);
        while self.pending.iter().any(|p| p.from == a && p.nonce == n) {
            n += 1;
        }
        n
    }

    // ----- sending -----

    /// Queues a call from `from` at its next nonce, without a signature.
    pub fn inject(&mut self, from: Address, to: Address, input: Vec<u8>) -> B256 {
        let nonce = self.pending_nonce(from);
        let hash = tx_hash_of(self.chain_id, from, nonce, to, &input);
        self.pending.push(Pending {
            hash,
            from,
            to,
            nonce,
            input: Bytes::from(input),
            max_fee: 0,
            prio: 0,
        });
        if self.auto_mine {
            self.mine();
        }
        hash
    }

    /// `eth_sendRawTransaction`: EIP-1559 only, a recovered sender, the nonce
    /// rules of `fake_chain.rs` (too low; replacement needs both fees up 10%;
    /// the same bytes are "already known").
    pub fn send_raw(&mut self, raw: &[u8]) -> Result<String, (i64, String)> {
        let env = TxEnvelope::decode_2718(&mut &raw[..])
            .map_err(|e| (-32602, format!("invalid raw transaction: {e}")))?;
        let TxEnvelope::Eip1559(signed) = &env else {
            return Err((-32602, "only EIP-1559 transactions".into()));
        };
        let tx = signed.tx();
        let from = env
            .recover_signer()
            .map_err(|e| (-32602, format!("bad signature: {e}")))?;
        let TxKind::Call(to) = tx.to else {
            return Err((-32602, "contract creation not supported".into()));
        };
        let p = Pending {
            hash: *signed.hash(),
            from,
            to,
            nonce: tx.nonce,
            input: tx.input.clone(),
            max_fee: tx.max_fee_per_gas,
            prio: tx.max_priority_fee_per_gas,
        };
        if self.is_mined(p.hash) || self.pending.iter().any(|q| q.hash == p.hash) {
            return Err((-32000, "already known".into()));
        }
        if p.nonce < self.nonce_of(from) {
            return Err((-32000, "nonce too low".into()));
        }
        if let Some(old) = self
            .pending
            .iter()
            .find(|q| q.from == from && q.nonce == p.nonce)
        {
            let enough = |new: u128, old: u128| new * 10 >= old * 11;
            if !(enough(p.max_fee, old.max_fee) && enough(p.prio, old.prio)) {
                return Err((-32000, "replacement transaction underpriced".into()));
            }
            self.pending
                .retain(|q| !(q.from == from && q.nonce == p.nonce));
        }
        let hash = p.hash;
        self.pending.push(p);
        if self.auto_mine {
            self.mine();
        }
        Ok(hash.to_string())
    }

    // ----- blocks -----

    /// One block: every pooled transaction that is next in its sender's
    /// nonce order, in submission order, run against the state so far.
    pub fn mine(&mut self) -> u64 {
        let number = self.head() + 1;
        let parent_hash = self.head_hash();
        let before = self.state.clone();
        let mut st = std::mem::take(&mut self.state);
        let mut txs: Vec<TxRecord> = Vec::new();
        let mut log_base = 0u64;
        while let Some(i) = self
            .pending
            .iter()
            .position(|p| p.nonce == st.nonces.get(&p.from).copied().unwrap_or(0))
        {
            let p = self.pending.remove(i);
            let (result, logs) = self.run(&mut st, p.from, p.to, &p.input, number, p.hash);
            *st.nonces.entry(p.from).or_default() += 1;
            let (success, revert, logs) = match result {
                Ok(_) => (true, None, logs),
                Err(why) => (false, Some(why), vec![]),
            };
            let n = logs.len() as u64;
            txs.push(TxRecord {
                tx: p,
                success,
                revert,
                logs,
                log_base,
            });
            log_base += n;
        }
        self.state = st;
        let mut h = format!(
            "block-{}-{number}-{}-{parent_hash}",
            self.chain_id, self.salt
        )
        .into_bytes();
        for t in &txs {
            h.extend_from_slice(t.tx.hash.as_slice());
        }
        self.blocks.push(Block {
            number,
            hash: keccak256(&h),
            parent_hash,
            state_before: before,
            txs,
        });
        number
    }

    /// Drops a pooled transaction, as a node that evicts it from its mempool:
    /// it is gone until someone sends it again.
    pub fn evict(&mut self, hash: B256) -> bool {
        let before = self.pending.len();
        self.pending.retain(|p| p.hash != hash);
        self.pending.len() != before
    }

    /// Whether a transaction waits in the pool.
    pub fn is_pending(&self, hash: B256) -> bool {
        self.pending.iter().any(|p| p.hash == hash)
    }

    /// Puts a pooled transaction first, as on a competing chain that saw it
    /// earlier (for reorganisations that change the order).
    pub fn prioritize(&mut self, hash: B256) {
        if let Some(i) = self.pending.iter().position(|p| p.hash == hash) {
            let p = self.pending.remove(i);
            self.pending.insert(0, p);
        }
    }

    /// `n` blocks, each mining what is ready (empty ones, mostly): moves the head.
    pub fn advance(&mut self, n: u64) {
        for _ in 0..n {
            self.mine();
        }
    }

    /// Removes the last `depth` blocks. Their blocks are rebuilt with new
    /// hashes when mined again.
    pub fn reorg(&mut self, depth: usize, mode: ReorgMode) {
        assert!(
            depth >= 1 && depth < self.blocks.len(),
            "cannot reorganise {depth} blocks"
        );
        let removed = self.blocks.split_off(self.blocks.len() - depth);
        self.state = removed[0].state_before.clone();
        self.salt += 1;
        if mode == ReorgMode::Requeue {
            let mut back: Vec<Pending> = removed
                .into_iter()
                .flat_map(|b| b.txs.into_iter().map(|t| t.tx))
                .collect();
            back.append(&mut self.pending);
            self.pending = back;
        }
    }

    // ----- execution -----

    /// Runs one top-level call. On a revert the state is left as it was and
    /// no logs are returned.
    fn run(
        &self,
        st: &mut State,
        from: Address,
        to: Address,
        input: &[u8],
        block_number: u64,
        tx_hash: B256,
    ) -> (Result<Vec<u8>, Revert>, Vec<RawLog>) {
        let saved = st.clone();
        let mut logs = Vec::new();
        let ctx = Ctx {
            block_number,
            tx_hash,
        };
        let r = self.dispatch(st, &ctx, from, to, input, &mut logs);
        if r.is_err() {
            *st = saved;
            logs.clear();
        }
        (r, logs)
    }

    fn dispatch(
        &self,
        st: &mut State,
        ctx: &Ctx,
        caller: Address,
        to: Address,
        input: &[u8],
        logs: &mut Vec<RawLog>,
    ) -> Result<Vec<u8>, Revert> {
        let d = &self.dep;
        if to == d.token {
            self.token_call(st, caller, input, logs)
        } else if to == d.messenger {
            self.messenger_call(st, ctx, caller, input, logs)
        } else if to == d.transmitter {
            self.transmitter_call(st, ctx, caller, input, logs)
        } else if to == d.minter {
            self.minter_call(input)
        } else if to == d.batch_relayer {
            let c = IBatchRelayer::relayAllCall::abi_decode(input, true)
                .map_err(|_| "bad batch call".to_string())?;
            if c.messages.len() != c.attestations.len() {
                return Err("length mismatch".into());
            }
            for (m, a) in c.messages.iter().zip(c.attestations.iter()) {
                self.receive_message(st, ctx, d.batch_relayer, m, a, logs)?;
            }
            Ok(vec![])
        } else {
            Ok(vec![]) // a plain account
        }
    }

    fn token_call(
        &self,
        st: &mut State,
        caller: Address,
        input: &[u8],
        logs: &mut Vec<RawLog>,
    ) -> Result<Vec<u8>, Revert> {
        let tok = self.dep.token;
        if sel_is::<IErc20::approveCall>(input) {
            let c = IErc20::approveCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            if !self.approve_noop {
                st.allowance.insert((caller, c.spender), c.value);
            }
            logs.push(RawLog::of(
                tok,
                &IErc20::Approval {
                    owner: caller,
                    spender: c.spender,
                    value: c.value,
                },
            ));
            Ok(true.abi_encode())
        } else if sel_is::<IErc20::allowanceCall>(input) {
            let c = IErc20::allowanceCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            Ok(st
                .allowance
                .get(&(c.owner, c.spender))
                .copied()
                .unwrap_or_default()
                .abi_encode())
        } else if sel_is::<IErc20::balanceOfCall>(input) {
            let c = IErc20::balanceOfCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            Ok(st
                .bal
                .get(&c.account)
                .copied()
                .unwrap_or_default()
                .abi_encode())
        } else if sel_is::<IErc20::totalSupplyCall>(input) {
            Ok(st.supply.abi_encode())
        } else if sel_is::<IErc20::transferCall>(input) {
            let c = IErc20::transferCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            self.move_tokens(st, caller, c.to, c.value, logs)?;
            Ok(true.abi_encode())
        } else if sel_is::<IErc20::transferFromCall>(input) {
            let c = IErc20::transferFromCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            self.transfer_from(st, caller, c.from, c.to, c.value, logs)?;
            Ok(true.abi_encode())
        } else {
            Err("token: unknown selector".into())
        }
    }

    fn move_tokens(
        &self,
        st: &mut State,
        from: Address,
        to: Address,
        value: U256,
        logs: &mut Vec<RawLog>,
    ) -> Result<(), Revert> {
        let bal = st.bal.get(&from).copied().unwrap_or_default();
        if bal < value {
            return Err("ERC20: transfer amount exceeds balance".into());
        }
        st.bal.insert(from, bal - value);
        *st.bal.entry(to).or_default() += value;
        logs.push(RawLog::of(
            self.dep.token,
            &IErc20::Transfer { from, to, value },
        ));
        Ok(())
    }

    fn transfer_from(
        &self,
        st: &mut State,
        spender: Address,
        from: Address,
        to: Address,
        value: U256,
        logs: &mut Vec<RawLog>,
    ) -> Result<(), Revert> {
        let allowed = st
            .allowance
            .get(&(from, spender))
            .copied()
            .unwrap_or_default();
        if allowed < value {
            return Err("ERC20: transfer amount exceeds allowance".into());
        }
        self.move_tokens(st, from, to, value, logs)?;
        // UNVERIFIED: USDC decrements the allowance even when it is the maximum.
        st.allowance.insert((from, spender), allowed - value);
        Ok(())
    }

    fn token_mint(
        &self,
        st: &mut State,
        to: Address,
        amount: U256,
        logs: &mut Vec<RawLog>,
    ) -> Result<(), Revert> {
        // FiatToken refuses to mint to the zero address.
        if to == Address::ZERO {
            return Err("FiatToken: mint to the zero address".into());
        }
        *st.bal.entry(to).or_default() += amount;
        st.supply += amount;
        let tok = self.dep.token;
        // VERIFIED on mainnet (T-005-11, Polygon USDC): FiatToken emits `Mint`
        // and then `Transfer(0x0 -> to)`.
        logs.push(RawLog::of(
            tok,
            &IErc20::Mint {
                minter: self.dep.minter,
                to,
                amount,
            },
        ));
        logs.push(RawLog::of(
            tok,
            &IErc20::Transfer {
                from: Address::ZERO,
                to,
                value: amount,
            },
        ));
        Ok(())
    }

    fn token_burn(&self, st: &mut State, amount: U256, logs: &mut Vec<RawLog>) {
        let minter = self.dep.minter;
        let bal = st.bal.get(&minter).copied().unwrap_or_default();
        st.bal.insert(minter, bal.saturating_sub(amount));
        st.supply = st.supply.saturating_sub(amount);
        let tok = self.dep.token;
        // VERIFIED on mainnet (T-005-11, Base USDC): FiatToken emits `Burn` and
        // then `Transfer(minter -> 0x0)`.
        logs.push(RawLog::of(
            tok,
            &IErc20::Burn {
                burner: minter,
                amount,
            },
        ));
        logs.push(RawLog::of(
            tok,
            &IErc20::Transfer {
                from: minter,
                to: Address::ZERO,
                value: amount,
            },
        ));
    }

    /// `_calcMinFeeAmount`, as `depositForBurn` uses it: no read, no switch.
    fn calc_min_fee(&self, amount: U256) -> U256 {
        let m = amount * self.min_fee / U256::from(MIN_FEE_MULTIPLIER);
        if m.is_zero() {
            U256::from(1u8)
        } else {
            m
        }
    }

    /// The external read `getMinFeeAmount`. `min_fee_reverts` affects only this.
    fn min_fee_amount(&self, amount: U256) -> Result<U256, Revert> {
        if self.min_fee_reverts {
            return Err("execution reverted".into());
        }
        if self.min_fee.is_zero() {
            return Ok(U256::ZERO);
        }
        if amount <= U256::from(1u8) {
            return Err("Amount too low".into());
        }
        Ok(self.calc_min_fee(amount))
    }

    fn messenger_call(
        &self,
        st: &mut State,
        _ctx: &Ctx,
        caller: Address,
        input: &[u8],
        logs: &mut Vec<RawLog>,
    ) -> Result<Vec<u8>, Revert> {
        use ITokenMessengerV2 as M;
        if sel_is::<M::depositForBurnCall>(input) {
            let c = M::depositForBurnCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            self.deposit_for_burn(
                st,
                caller,
                (c.amount, c.destinationDomain, c.mintRecipient, c.burnToken),
                (c.destinationCaller, c.maxFee, c.minFinalityThreshold),
                Bytes::new(),
                logs,
            )?;
            Ok(vec![])
        } else if sel_is::<M::depositForBurnWithHookCall>(input) {
            let c = M::depositForBurnWithHookCall::abi_decode(input, true)
                .map_err(|e| e.to_string())?;
            if c.hookData.is_empty() {
                return Err("Hook data is empty".into());
            }
            self.deposit_for_burn(
                st,
                caller,
                (c.amount, c.destinationDomain, c.mintRecipient, c.burnToken),
                (c.destinationCaller, c.maxFee, c.minFinalityThreshold),
                c.hookData,
                logs,
            )?;
            Ok(vec![])
        } else if sel_is::<M::localMinterCall>(input) {
            Ok(self.dep.minter.abi_encode())
        } else if sel_is::<M::localMessageTransmitterCall>(input) {
            Ok(self.dep.transmitter.abi_encode())
        } else if sel_is::<M::messageBodyVersionCall>(input) {
            Ok(BURN_BODY_VERSION.abi_encode())
        } else if sel_is::<M::remoteTokenMessengersCall>(input) {
            let c =
                M::remoteTokenMessengersCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            Ok(self
                .remote_messengers
                .get(&c.domain)
                .copied()
                .unwrap_or_default()
                .abi_encode())
        } else if sel_is::<M::minFeeCall>(input) {
            Ok(self.min_fee.abi_encode())
        } else if sel_is::<M::getMinFeeAmountCall>(input) {
            let c = M::getMinFeeAmountCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            Ok(self.min_fee_amount(c.amount)?.abi_encode())
        } else {
            Err("messenger: unknown selector".into())
        }
    }

    /// `TokenMessengerV2._depositForBurn`, in the contract's order.
    fn deposit_for_burn(
        &self,
        st: &mut State,
        caller: Address,
        (amount, destination_domain, mint_recipient, burn_token): (U256, u32, B256, Address),
        (destination_caller, max_fee, min_finality): (B256, U256, u32),
        hook_data: Bytes,
        logs: &mut Vec<RawLog>,
    ) -> Result<(), Revert> {
        if self.burn_reverts {
            return Err("forced revert (test)".into());
        }
        if amount.is_zero() {
            return Err("Amount must be nonzero".into());
        }
        if mint_recipient.is_zero() {
            return Err("Mint recipient must be nonzero".into());
        }
        if max_fee >= amount {
            return Err("Max fee must be less than amount".into());
        }
        if !self.min_fee.is_zero() && max_fee < self.calc_min_fee(amount) {
            return Err("Insufficient max fee".into());
        }
        let dest_messenger = self
            .remote_messengers
            .get(&destination_domain)
            .copied()
            .filter(|m| !m.is_zero())
            .ok_or("No TokenMessenger for domain")?;
        if destination_domain == self.local_domain {
            return Err("Domain is local domain".into());
        }
        if burn_token != self.dep.token {
            return Err("Burn token not supported".into());
        }
        // _depositAndBurn: transferFrom(sender -> minter), then minter.burn.
        self.transfer_from(
            st,
            self.dep.messenger,
            caller,
            self.dep.minter,
            amount,
            logs,
        )?;
        let limit = self
            .burn_limits
            .get(&burn_token)
            .copied()
            .unwrap_or_default();
        if limit.is_zero() || amount > limit {
            return Err("Burn amount exceeds per tx limit".into());
        }
        self.token_burn(st, amount, logs);
        // MessageTransmitterV2.sendMessage, called by the messenger.
        let body = BurnMessageV2 {
            version: BURN_BODY_VERSION,
            burn_token: address_to_bytes32(burn_token),
            mint_recipient,
            amount,
            message_sender: address_to_bytes32(caller),
            max_fee,
            fee_executed: U256::ZERO,
            expiration_block: U256::ZERO,
            hook_data: hook_data.clone(),
        }
        .encode();
        let message = MessageV2 {
            version: MESSAGE_VERSION,
            source_domain: self.local_domain,
            destination_domain,
            nonce: B256::ZERO,
            sender: address_to_bytes32(self.dep.messenger),
            recipient: dest_messenger,
            destination_caller,
            min_finality_threshold: min_finality,
            finality_threshold_executed: 0,
            body: Bytes::from(body),
        }
        .encode();
        logs.push(RawLog::of(
            self.dep.transmitter,
            &IMessageTransmitterV2::MessageSent {
                message: Bytes::from(message),
            },
        ));
        logs.push(RawLog::of(
            self.dep.messenger,
            &ITokenMessengerV2::DepositForBurn {
                burnToken: burn_token,
                amount,
                depositor: caller,
                mintRecipient: mint_recipient,
                destinationDomain: destination_domain,
                destinationTokenMessenger: dest_messenger,
                destinationCaller: destination_caller,
                maxFee: max_fee,
                minFinalityThreshold: min_finality,
                hookData: hook_data,
            },
        ));
        Ok(())
    }

    fn transmitter_call(
        &self,
        st: &mut State,
        ctx: &Ctx,
        caller: Address,
        input: &[u8],
        logs: &mut Vec<RawLog>,
    ) -> Result<Vec<u8>, Revert> {
        use IMessageTransmitterV2 as T;
        if sel_is::<T::receiveMessageCall>(input) {
            let c = T::receiveMessageCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            self.receive_message(st, ctx, caller, &c.message, &c.attestation, logs)?;
            Ok(true.abi_encode())
        } else if sel_is::<T::usedNoncesCall>(input) {
            let c = T::usedNoncesCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            // `usedNonces[bytes32(0)]` is set at initialisation.
            let used = c.nonce.is_zero() || st.used_nonces.contains_key(&c.nonce);
            Ok(U256::from(u8::from(used)).abi_encode())
        } else if sel_is::<T::localDomainCall>(input) {
            Ok(self.local_domain.abi_encode())
        } else if sel_is::<T::versionCall>(input) {
            Ok(MESSAGE_VERSION.abi_encode())
        } else {
            Err("transmitter: unknown selector".into())
        }
    }

    /// `MessageTransmitterV2.receiveMessage` with the messenger's and the
    /// minter's work inlined, in the contracts' order.
    fn receive_message(
        &self,
        st: &mut State,
        ctx: &Ctx,
        caller: Address,
        message: &[u8],
        attestation: &[u8],
        logs: &mut Vec<RawLog>,
    ) -> Result<(), Revert> {
        if attestation != fake_attestation(message).as_ref() {
            return Err("Invalid attestation".into());
        }
        let m = MessageV2::decode(message)?;
        if m.destination_domain != self.local_domain {
            return Err("Invalid destination domain".into());
        }
        if !m.destination_caller.is_zero() && m.destination_caller != address_to_bytes32(caller) {
            return Err("Invalid caller for message".into());
        }
        if m.version != MESSAGE_VERSION {
            return Err("Invalid message version".into());
        }
        if self.receive_reverts_all || self.receive_reverts_nonces.contains(&m.nonce) {
            return Err("forced revert (test)".into());
        }
        if st.used_nonces.contains_key(&m.nonce) || m.nonce.is_zero() {
            // `usedNonces[bytes32(0)]` is set at initialisation: a zero nonce is never valid.
            return Err("Nonce already used".into());
        }
        st.used_nonces.insert(m.nonce, ctx.tx_hash);
        // The recipient is the messenger: handleReceive{Finalized,Unfinalized}Message.
        if bytes32_to_address(m.recipient) != self.dep.messenger {
            return Err("recipient is not a message handler".into());
        }
        if self.remote_messengers.get(&m.source_domain) != Some(&m.sender) {
            return Err("Remote TokenMessenger unsupported".into());
        }
        // Below 2000 the unfinalized handler runs, which wants at least 500.
        if m.finality_threshold_executed < TOKEN_MESSENGER_MIN_FINALITY_THRESHOLD {
            return Err("Unsupported finality threshold".into());
        }
        let b = BurnMessageV2::decode(&m.body)?;
        if b.version != BURN_BODY_VERSION {
            return Err("Invalid message body version".into());
        }
        if !b.expiration_block.is_zero() && b.expiration_block <= U256::from(ctx.block_number) {
            return Err("Message expired and must be re-signed".into());
        }
        let fee = b.fee_executed;
        if !(fee.is_zero() || fee < b.amount) {
            return Err("Fee equals or exceeds amount".into());
        }
        if fee > b.max_fee {
            return Err("Fee exceeds max fee".into());
        }
        let recipient = bytes32_to_address(b.mint_recipient);
        let local_token = self
            .remote_tokens
            .get(&(m.source_domain, b.burn_token))
            .copied()
            .ok_or("Mint token not supported")?;
        if local_token != self.dep.token {
            return Err("Mint token not supported".into());
        }
        self.token_mint(st, recipient, b.amount - fee, logs)?;
        if !fee.is_zero() {
            self.token_mint(st, self.dep.fee_recipient, fee, logs)?;
        }
        logs.push(RawLog::of(
            self.dep.messenger,
            &ITokenMessengerV2::MintAndWithdraw {
                mintRecipient: recipient,
                amount: b.amount - fee,
                mintToken: local_token,
                feeCollected: fee,
            },
        ));
        logs.push(RawLog::of(
            self.dep.transmitter,
            &IMessageTransmitterV2::MessageReceived {
                caller,
                sourceDomain: m.source_domain,
                nonce: m.nonce,
                sender: m.sender,
                finalityThresholdExecuted: m.finality_threshold_executed,
                messageBody: m.body.clone(),
            },
        ));
        Ok(())
    }

    fn minter_call(&self, input: &[u8]) -> Result<Vec<u8>, Revert> {
        use ITokenMinterV2 as M;
        if sel_is::<M::burnLimitsPerMessageCall>(input) {
            let c =
                M::burnLimitsPerMessageCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            Ok(self
                .burn_limits
                .get(&c.token)
                .copied()
                .unwrap_or_default()
                .abi_encode())
        } else if sel_is::<M::getLocalTokenCall>(input) {
            let c = M::getLocalTokenCall::abi_decode(input, true).map_err(|e| e.to_string())?;
            Ok(self
                .remote_tokens
                .get(&(c.remoteDomain, c.remoteToken))
                .copied()
                .unwrap_or_default()
                .abi_encode())
        } else {
            Err("minter: unknown selector".into())
        }
    }

    // ----- JSON-RPC -----

    fn log_json(&self, b: &Block, t: &TxRecord, tx_index: usize, i: usize, l: &RawLog) -> Value {
        json!({
            "address": l.address.to_string(),
            "topics": l.topics.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            "data": l.data.to_string(),
            "blockNumber": format!("0x{:x}", b.number),
            "transactionHash": t.tx.hash.to_string(),
            "transactionIndex": format!("0x{tx_index:x}"),
            "blockHash": b.hash.to_string(),
            "logIndex": format!("0x{:x}", t.log_base + i as u64),
            "removed": false
        })
    }

    pub fn receipt_json(&self, hash: B256) -> Value {
        let Some((b, ti)) = self.find_tx(hash) else {
            return Value::Null;
        };
        let t = &b.txs[ti];
        let logs: Vec<Value> = t
            .logs
            .iter()
            .enumerate()
            .map(|(i, l)| self.log_json(b, t, ti, i, l))
            .collect();
        let mut r = crate::test_support::receipt_json(
            &hash.to_string(),
            b.number,
            ti as u64,
            &t.tx.from.to_string(),
            &t.tx.to.to_string(),
            t.success,
            logs,
        );
        r["blockHash"] = json!(b.hash.to_string());
        r
    }

    fn block_json(&self, b: &Block) -> Value {
        // Transactions are not listed (native transfers are not modelled).
        json!({
            "number": format!("0x{:x}", b.number),
            "hash": b.hash.to_string(),
            "parentHash": b.parent_hash.to_string(),
            "nonce": "0x0000000000000000",
            "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
            "logsBloom": format!("0x{}", "0".repeat(512)),
            "transactionsRoot": B256::ZERO.to_string(),
            "stateRoot": B256::ZERO.to_string(),
            "receiptsRoot": B256::ZERO.to_string(),
            "miner": Address::ZERO.to_string(),
            "difficulty": "0x0",
            "totalDifficulty": "0x0",
            "extraData": "0x",
            "size": "0x0",
            "gasLimit": "0x1c9c380",
            "gasUsed": "0x0",
            "timestamp": format!("0x{:x}", 1_700_000_000 + b.number * self.secs_per_block),
            "transactions": [],
            "uncles": []
        })
    }

    fn block_number_param(&self, v: &Value) -> Result<u64, (i64, String)> {
        match v.as_str() {
            Some("latest") | Some("pending") | Some("safe") | Some("finalized") | None => {
                Ok(self.head())
            }
            Some("earliest") => Ok(self.blocks[0].number),
            Some(h) => u64::from_str_radix(h.trim_start_matches("0x"), 16)
                .map_err(|e| (-32602, e.to_string())),
        }
    }

    fn get_logs(&self, f: &Value) -> Result<Value, (i64, String)> {
        let addrs: Vec<Address> = match &f["address"] {
            Value::String(s) => vec![Address::from_str(s).map_err(|e| (-32602, e.to_string()))?],
            Value::Array(a) => a
                .iter()
                .filter_map(|x| x.as_str().and_then(|s| Address::from_str(s).ok()))
                .collect(),
            _ => vec![],
        };
        let topics: Vec<Option<Vec<B256>>> = f["topics"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| match t {
                        Value::String(s) => B256::from_str(s).ok().map(|h| vec![h]),
                        Value::Array(xs) => Some(
                            xs.iter()
                                .filter_map(|x| x.as_str().and_then(|s| B256::from_str(s).ok()))
                                .collect(),
                        ),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (from, to) = if let Some(bh) = f["blockHash"].as_str() {
            let bh = B256::from_str(bh).map_err(|e| (-32602, e.to_string()))?;
            match self.blocks.iter().find(|b| b.hash == bh) {
                Some(b) => (b.number, b.number),
                None => return Err((-32000, "unknown block".into())),
            }
        } else {
            (
                self.block_number_param(&f["fromBlock"])?,
                self.block_number_param(&f["toBlock"])?,
            )
        };
        let mut out = vec![];
        for b in self
            .blocks
            .iter()
            .filter(|b| b.number >= from && b.number <= to)
        {
            for (ti, t) in b.txs.iter().enumerate() {
                for (i, l) in t.logs.iter().enumerate() {
                    if !addrs.is_empty() && !addrs.contains(&l.address) {
                        continue;
                    }
                    let ok = topics.iter().enumerate().all(|(k, want)| match want {
                        None => true,
                        Some(set) => l.topics.get(k).is_some_and(|t| set.contains(t)),
                    });
                    if ok {
                        out.push(self.log_json(b, t, ti, i, l));
                    }
                }
            }
        }
        Ok(Value::Array(out))
    }

    /// The error set for a `receiveMessage` call of this method, if any.
    fn receive_call_error(&self, method: &str, input: &[u8]) -> Option<(i64, String)> {
        if self.receive_call_errors.is_empty()
            || !sel_is::<IMessageTransmitterV2::receiveMessageCall>(input)
        {
            return None;
        }
        let c = IMessageTransmitterV2::receiveMessageCall::abi_decode(input, true).ok()?;
        let m = MessageV2::decode(&c.message).ok()?;
        self.receive_call_errors
            .get(&(method.to_string(), m.nonce))
            .cloned()
    }

    /// The JSON-RPC surface. `code_override` lets an endpoint answer
    /// `eth_getCode` differently from the chain (see `Endpoint`).
    pub fn handle(&mut self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        let addr = |v: &Value| -> Result<Address, (i64, String)> {
            Address::from_str(v.as_str().unwrap_or("")).map_err(|e| (-32602, e.to_string()))
        };
        match method {
            "eth_chainId" => Ok(json!(format!("0x{:x}", self.chain_id))),
            "eth_blockNumber" => Ok(json!(format!("0x{:x}", self.head()))),
            "eth_gasPrice" => Ok(json!("0x3b9aca00")),
            "eth_maxPriorityFeePerGas" => Ok(json!("0x3b9aca00")),
            "eth_feeHistory" => Ok(json!({
                "baseFeePerGas": [format!("0x{:x}", self.base_fee), format!("0x{:x}", self.base_fee)],
                "gasUsedRatio": [0.5],
                "oldestBlock": "0x9",
                "reward": [[format!("0x{:x}", self.priority_fee)]]
            })),
            "eth_getBalance" => {
                let a = addr(&params[0])?;
                let v = self.state.native.get(&a).copied().unwrap_or_default();
                Ok(json!(format!("0x{v:x}")))
            }
            "eth_getCode" => {
                let a = addr(&params[0])?;
                let c = self.code.get(&a).cloned().unwrap_or_default();
                Ok(json!(c.to_string()))
            }
            "eth_getTransactionCount" => {
                let a = addr(&params[0])?;
                let n = if params[1].as_str() == Some("pending") {
                    self.pending_nonce(a)
                } else {
                    self.nonce_of(a)
                };
                Ok(json!(format!("0x{n:x}")))
            }
            "eth_getBlockByNumber" => {
                let n = self.block_number_param(&params[0])?;
                Ok(self
                    .blocks
                    .iter()
                    .find(|b| b.number == n)
                    .map(|b| self.block_json(b))
                    .unwrap_or(Value::Null))
            }
            "eth_getTransactionReceipt" => {
                let h = B256::from_str(params[0].as_str().unwrap_or(""))
                    .map_err(|e| (-32602, e.to_string()))?;
                Ok(self.receipt_json(h))
            }
            "eth_getLogs" => self.get_logs(&params[0]),
            "eth_call" | "eth_estimateGas" => {
                let call = &params[0];
                let data = call["data"]
                    .as_str()
                    .or_else(|| call["input"].as_str())
                    .unwrap_or("0x");
                let input =
                    alloy::primitives::hex::decode(data).map_err(|e| (-32602, e.to_string()))?;
                let from = if call["from"].is_string() {
                    addr(&call["from"])?
                } else {
                    Address::ZERO
                };
                let to = addr(&call["to"])?;
                if let Some(e) = self.receive_call_error(method, &input) {
                    return Err(e);
                }
                let mut st = self.state.clone();
                // Calls see the head block's number.
                let (r, _) = self.run(&mut st, from, to, &input, self.head(), B256::ZERO);
                match (method, r) {
                    ("eth_call", Ok(out)) => Ok(json!(format!("0x{}", hex::encode(out)))),
                    ("eth_estimateGas", Ok(_)) => Ok(json!("0x30d40")),
                    (_, Err(why)) => Err((3, format!("execution reverted: {why}"))),
                    _ => unreachable!(),
                }
            }
            "eth_sendRawTransaction" => {
                let raw = alloy::primitives::hex::decode(params[0].as_str().unwrap_or(""))
                    .map_err(|e| (-32602, e.to_string()))?;
                self.send_raw(&raw).map(Value::from)
            }
            other => Err((-32601, format!("method not found: {other}"))),
        }
    }
}

struct Ctx {
    block_number: u64,
    tx_hash: B256,
}

/// Signs an EIP-1559 call with `signer`, for `send_raw` and for the sweeper's
/// own code path in later tasks.
pub fn sign_call(
    signer: &alloy::signers::local::PrivateKeySigner,
    chain_id: u64,
    nonce: u64,
    to: Address,
    input: Vec<u8>,
    fees: (u128, u128),
) -> Vec<u8> {
    use alloy::consensus::{SignableTransaction, TxEip1559};
    use alloy::eips::eip2718::Encodable2718;
    use alloy::signers::SignerSync;
    let tx = TxEip1559 {
        chain_id,
        nonce,
        gas_limit: 300_000,
        max_fee_per_gas: fees.0,
        max_priority_fee_per_gas: fees.1,
        to: TxKind::Call(to),
        value: U256::ZERO,
        access_list: Default::default(),
        input: Bytes::from(input),
    };
    let sig = signer.sign_hash_sync(&tx.signature_hash()).unwrap();
    TxEnvelope::from(tx.into_signed(sig)).encoded_2718()
}

// ----------------------------- the RPC endpoint -----------------------------

/// How one endpoint of a chain departs from the chain, for the sender check's
/// two-endpoint reads: its own answer for `eth_getCode`, and methods that fail.
#[derive(Default)]
pub struct Endpoint {
    pub code: HashMap<Address, Bytes>,
    /// Method name -> JSON-RPC error answered instead of the result.
    pub fail: HashMap<String, (i64, String)>,
    /// Every method fails.
    pub fail_all: Option<(i64, String)>,
    /// The next this many `eth_getLogs` answer an empty list, as an endpoint
    /// that has not indexed the range yet.
    pub empty_get_logs: u32,
    /// `eth_getTransactionReceipt` answers null, as an endpoint whose receipt
    /// index lags the nonce.
    pub hide_receipts: bool,
}

pub type SharedEndpoint = Arc<Mutex<Endpoint>>;

/// Serves `chain` over HTTP JSON-RPC.
pub async fn serve(chain: SharedCctp) -> MockServer {
    serve_endpoint(chain, Arc::new(Mutex::new(Endpoint::default()))).await
}

/// Serves `chain` as one endpoint with its own `overrides`; two endpoints on
/// one chain can then disagree.
pub async fn serve_endpoint(chain: SharedCctp, overrides: SharedEndpoint) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let respond = |item: &Value| -> Value {
                let method = item["method"].as_str().unwrap_or("");
                let params = &item["params"];
                let result = {
                    let mut ep = overrides.lock().unwrap();
                    if let Some(e) = ep.fail_all.clone().or_else(|| ep.fail.get(method).cloned()) {
                        Err(e)
                    } else if method == "eth_getLogs" && ep.empty_get_logs > 0 {
                        ep.empty_get_logs -= 1;
                        Ok(json!([]))
                    } else if method == "eth_getTransactionReceipt" && ep.hide_receipts {
                        Ok(Value::Null)
                    } else if method == "eth_getCode" {
                        let a = Address::from_str(params[0].as_str().unwrap_or("")).ok();
                        match a.and_then(|a| ep.code.get(&a).cloned()) {
                            Some(c) => Ok(json!(c.to_string())),
                            None => chain.lock().unwrap().handle(method, params),
                        }
                    } else {
                        chain.lock().unwrap().handle(method, params)
                    }
                };
                match result {
                    Ok(v) => json!({"jsonrpc": "2.0", "id": item["id"], "result": v}),
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0", "id": item["id"],
                        "error": {"code": code, "message": message}
                    }),
                }
            };
            let out = match &body {
                Value::Array(items) => Value::Array(items.iter().map(respond).collect()),
                single => respond(single),
            };
            ResponseTemplate::new(200).set_body_json(out)
        })
        .mount(&server)
        .await;
    server
}

// ------------------------------ the attestation API ------------------------------

/// How the stub answers `GET /v2/messages/{domain}?transactionHash=`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrisMode {
    /// Not found: pending as a 404 with the body the real API gave for a
    /// transaction it had not indexed, `{"error": "Message not found for
    /// provided parameters"}` (observed, T-005-11; Circle documents
    /// `{"code": 404, "message": "Not found."}`).
    NotFound,
    /// Pending as `{"messages": []}`. Not seen from the real API, which
    /// answered an unindexed transaction with a 404 (T-005-11); kept because
    /// evmhot reads it as pending too. Whether the real API ever
    /// answers this way.
    EmptyList,
    /// 429. UNVERIFIED: Circle documents no 429, so the body is invented.
    RateLimited,
    /// 500. UNVERIFIED body.
    ServerError,
    /// Known but not attested: `message: "0x"`, `attestation: "PENDING"`,
    /// `pending_confirmations`, no decoded message (documented).
    PendingConfirmations,
    /// Attested, once the finality delay (if any) has passed.
    Complete,
}

#[derive(Clone, Debug)]
struct Attested {
    message: Vec<u8>,
    nonce: B256,
    attestation: Bytes,
    expiration_block: u64,
    event_nonce: u64,
}

/// A re-attestation accepted by the `POST`, applied by the next `GET`.
#[derive(Clone, Debug)]
struct QueuedReattest {
    nonce: B256,
    /// Set the message to finalized (2000).
    finalize: bool,
    /// A new `expirationBlock`, for an expired message.
    new_expiration: Option<u64>,
}

struct IrisInner {
    mode: IrisMode,
    per_tx: HashMap<B256, IrisMode>,
    /// Blocks after the destination's head at which a message expires; 0 means
    /// `expirationBlock` 0 (never).
    expiry_blocks: u64,
    /// A burn is attested only this many source blocks after its own.
    finality_delay_blocks: u64,
    delay_reason: Option<String>,
    report_mint_tx: bool,
    reattest_supported: bool,
    /// Renew the expiry of a live (not yet expired) message when asked. ASSUMED:
    /// Circle documents no such thing (plan.md, unverified).
    reattest_renews_live: bool,
    /// Answer a re-attestation with the nonce in decimal (Circle's example) rather than hex.
    reattest_nonce_decimal: bool,
    fee_executed: U256,
    /// Filled when the stub completes the attestation, never before.
    attested: HashMap<B256, Vec<Attested>>,
    reattest_queue: Vec<QueuedReattest>,
    requests: Vec<String>,
}

/// Circle's attestation API over a source and a destination fake chain.
pub struct IrisStub {
    source: SharedCctp,
    dest: SharedCctp,
    inner: Mutex<IrisInner>,
}

/// What the real `GET /v2/messages` answered for a transaction it had not
/// indexed (observed on 30 Nov 2026, T-005-11; not Circle's documented shape).
fn messages_not_found() -> (u16, String) {
    (
        404,
        r#"{"error":"Message not found for provided parameters"}"#.to_string(),
    )
}

/// Circle's documented error body: `{"code": n, "message": ...}`.
fn error_body(code: u16) -> (u16, String) {
    let message = match code {
        400 => "Bad request.",
        404 => "Not found.",
        429 => "Too many requests.", // UNVERIFIED
        _ => "Internal error.",      // UNVERIFIED
    };
    (code, json!({"code": code, "message": message}).to_string())
}

impl IrisStub {
    pub fn new(source: SharedCctp, dest: SharedCctp) -> Arc<Self> {
        Arc::new(Self {
            source,
            dest,
            inner: Mutex::new(IrisInner {
                mode: IrisMode::Complete,
                per_tx: HashMap::new(),
                expiry_blocks: 0,
                finality_delay_blocks: 0,
                delay_reason: None,
                report_mint_tx: false,
                reattest_supported: true,
                reattest_renews_live: false,
                reattest_nonce_decimal: false,
                fee_executed: U256::ZERO,
                attested: HashMap::new(),
                reattest_queue: vec![],
                requests: vec![],
            }),
        })
    }

    pub fn set_mode(&self, mode: IrisMode) {
        self.inner.lock().unwrap().mode = mode;
    }

    pub fn set_mode_for(&self, burn_tx: B256, mode: IrisMode) {
        self.inner.lock().unwrap().per_tx.insert(burn_tx, mode);
    }

    /// `expirationBlock = destination head + blocks` when a message is
    /// attested; 0 for no expiry (the default).
    pub fn set_expiry_blocks(&self, blocks: u64) {
        self.inner.lock().unwrap().expiry_blocks = blocks;
    }

    /// The stub attests a burn only once the source head is `blocks` past the
    /// burn's block; until then the answer is `pending_confirmations`.
    pub fn set_finality_delay_blocks(&self, blocks: u64) {
        self.inner.lock().unwrap().finality_delay_blocks = blocks;
    }

    pub fn set_delay_reason(&self, reason: Option<&str>) {
        self.inner.lock().unwrap().delay_reason = reason.map(str::to_string);
    }

    /// Report `destinationMintTxHash` (verified field) once minted.
    pub fn set_report_mint_tx(&self, on: bool) {
        self.inner.lock().unwrap().report_mint_tx = on;
    }

    /// Whether `POST /v2/reattest` works at all.
    pub fn set_reattest_supported(&self, on: bool) {
        self.inner.lock().unwrap().reattest_supported = on;
    }

    /// Whether a re-attestation also renews the expiry of a message that has
    /// not expired yet (off by default; an assumption, see `IrisInner`).
    pub fn set_reattest_renews_live(&self, on: bool) {
        self.inner.lock().unwrap().reattest_renews_live = on;
    }

    /// Answer re-attestations with a decimal nonce, as Circle's example does.
    pub fn set_reattest_nonce_decimal(&self, on: bool) {
        self.inner.lock().unwrap().reattest_nonce_decimal = on;
    }

    /// The `feeExecuted` the attester writes into new attestations.
    pub fn set_fee_executed(&self, fee: U256) {
        self.inner.lock().unwrap().fee_executed = fee;
    }

    /// `"GET /v2/messages/6?transactionHash=0x.."` and `"POST /v2/reattest/0x.."`, in order.
    pub fn requests(&self) -> Vec<String> {
        self.inner.lock().unwrap().requests.clone()
    }

    /// The attested message for a burn transaction (after a `Complete` answer).
    pub fn attested(&self, burn_tx: B256, index: usize) -> Option<(Bytes, Bytes, B256, u64)> {
        let g = self.inner.lock().unwrap();
        g.attested
            .get(&burn_tx)
            .and_then(|v| v.get(index))
            .map(|a| {
                (
                    Bytes::from(a.message.clone()),
                    a.attestation.clone(),
                    a.nonce,
                    a.expiration_block,
                )
            })
    }

    fn expiration_for(&self, g: &IrisInner) -> u64 {
        if g.expiry_blocks == 0 {
            0
        } else {
            self.dest.lock().unwrap().head() + g.expiry_blocks
        }
    }

    /// The attester's work on one raw message from the source chain: the
    /// nonce, the finality executed, the fee and the expiry are filled in here
    /// and nowhere earlier.
    fn attest(&self, g: &IrisInner, tx: B256, idx: usize, raw: &[u8]) -> Attested {
        let mut m = MessageV2::decode(raw).expect("the fake chain's message");
        let mut d = b"fake-iris-nonce".to_vec();
        d.extend_from_slice(tx.as_slice());
        d.extend_from_slice(&(idx as u64).to_be_bytes());
        m.nonce = keccak256(&d);
        m.finality_threshold_executed = if m.min_finality_threshold > 1000 {
            FINALITY_THRESHOLD_FINALIZED
        } else {
            1000
        };
        let expiration_block = self.expiration_for(g);
        let mut b = BurnMessageV2::decode(&m.body).expect("the fake chain's burn body");
        b.fee_executed = g.fee_executed;
        b.expiration_block = U256::from(expiration_block);
        m.body = Bytes::from(b.encode());
        let message = m.encode();
        Attested {
            attestation: fake_attestation(&message),
            nonce: m.nonce,
            message,
            expiration_block,
            event_nonce: 9000 + idx as u64,
        }
    }

    /// What Circle sends while the attestation is unavailable: an empty
    /// message, `PENDING`, no decoded message.
    fn pending_json(&self, g: &IrisInner, idx: usize) -> Value {
        json!({
            "message": "0x",
            "attestation": "PENDING",
            "eventNonce": (9000 + idx as u64).to_string(),
            "cctpVersion": 2,
            "status": "pending_confirmations",
            "decodedMessage": null,
            "delayReason": g.delay_reason,
        })
    }

    fn complete_json(&self, g: &IrisInner, a: &Attested) -> Value {
        let m = MessageV2::decode(&a.message).unwrap();
        let b = BurnMessageV2::decode(&m.body).unwrap();
        let mint_tx = if g.report_mint_tx {
            self.dest.lock().unwrap().mint_tx(a.nonce)
        } else {
            None
        };
        let mut v = json!({
            "message": Bytes::from(a.message.clone()).to_string(),
            "attestation": a.attestation.to_string(),
            "eventNonce": a.event_nonce.to_string(),
            "cctpVersion": 2,
            "status": "complete",
            "decodedMessage": {
                "sourceDomain": m.source_domain.to_string(),
                "destinationDomain": m.destination_domain.to_string(),
                "nonce": a.nonce.to_string(),
                "sender": bytes32_to_address(m.sender).to_string(),
                "recipient": bytes32_to_address(m.recipient).to_string(),
                "destinationCaller": bytes32_to_address(m.destination_caller).to_string(),
                "minFinalityThreshold": m.min_finality_threshold.to_string(),
                "finalityThresholdExecuted": m.finality_threshold_executed.to_string(),
                "messageBody": m.body.to_string(),
                "decodedMessageBody": {
                    "burnToken": bytes32_to_address(b.burn_token).to_string(),
                    "mintRecipient": bytes32_to_address(b.mint_recipient).to_string(),
                    "amount": b.amount.to_string(),
                    "messageSender": bytes32_to_address(b.message_sender).to_string(),
                    "maxFee": b.max_fee.to_string(),
                    "feeExecuted": b.fee_executed.to_string(),
                    "expirationBlock": b.expiration_block.to_string(),
                    "hookData": b.hook_data.to_string()
                }
            },
            "delayReason": g.delay_reason,
        });
        if let Some(h) = mint_tx {
            v["destinationMintTxHash"] = json!(h.to_string());
        }
        v
    }

    /// Applies the accepted re-attestations: the message is re-signed.
    fn apply_reattests(&self, g: &mut IrisInner) {
        let queue = std::mem::take(&mut g.reattest_queue);
        for q in queue {
            for list in g.attested.values_mut() {
                for a in list.iter_mut().filter(|a| a.nonce == q.nonce) {
                    let mut m = MessageV2::decode(&a.message).unwrap();
                    let mut b = BurnMessageV2::decode(&m.body).unwrap();
                    if q.finalize {
                        m.finality_threshold_executed = FINALITY_THRESHOLD_FINALIZED;
                    }
                    if let Some(e) = q.new_expiration {
                        b.expiration_block = U256::from(e);
                        a.expiration_block = e;
                    }
                    m.body = Bytes::from(b.encode());
                    a.message = m.encode();
                    a.attestation = fake_attestation(&a.message);
                }
            }
        }
    }

    /// `GET /v2/messages/{domain}?transactionHash=` as (status, body).
    pub fn http_get_messages(&self, domain: u32, tx: B256) -> (u16, String) {
        let mut g = self.inner.lock().unwrap();
        g.requests
            .push(format!("GET /v2/messages/{domain}?transactionHash={tx}"));
        let mode = g.per_tx.get(&tx).copied().unwrap_or(g.mode);
        let (raws, burn_block, src_head) = {
            let src = self.source.lock().unwrap();
            if domain != src.local_domain {
                return messages_not_found();
            }
            (
                src.messages_sent(tx),
                src.tx_block(tx).map(|(n, _)| n),
                src.head(),
            )
        };
        match mode {
            IrisMode::NotFound => messages_not_found(),
            IrisMode::EmptyList => (200, r#"{"messages":[]}"#.to_string()),
            IrisMode::RateLimited => error_body(429),
            IrisMode::ServerError => error_body(500),
            IrisMode::PendingConfirmations | IrisMode::Complete => {
                let Some(burn_block) = burn_block.filter(|_| !raws.is_empty()) else {
                    return messages_not_found(); // not indexed, or the burn left the chain
                };
                let attested_now =
                    mode == IrisMode::Complete && src_head >= burn_block + g.finality_delay_blocks;
                let msgs: Vec<Value> = if attested_now {
                    if !g.attested.contains_key(&tx) {
                        let list: Vec<Attested> = raws
                            .iter()
                            .enumerate()
                            .map(|(i, r)| self.attest(&g, tx, i, r))
                            .collect();
                        g.attested.insert(tx, list);
                    }
                    self.apply_reattests(&mut g);
                    g.attested[&tx]
                        .iter()
                        .map(|a| self.complete_json(&g, a))
                        .collect()
                } else {
                    (0..raws.len()).map(|i| self.pending_json(&g, i)).collect()
                };
                (
                    200,
                    json!({"sourceTxHash": tx.to_string(), "messages": msgs}).to_string(),
                )
            }
        }
    }

    /// `POST /v2/reattest/{nonce}` as (status, body). Asynchronous, as the
    /// documented response ("requested") says: the request is queued and the
    /// next `GET` shows the new attestation.
    ///
    /// Eligibility is INVENTED where Circle is silent: the message must be
    /// pre-finality (executed below 2000) or past its `expirationBlock`;
    /// anything else is `400 Bad request.`. Renewing an expiry is what
    /// Circle's guide describes for fast messages; standard (2000) messages
    /// carry `expirationBlock` 0 on mainnet (T-005-11), so evmhot never asks
    /// for theirs, and only a test that gives one an expiry reaches this.
    pub fn http_reattest(&self, nonce: B256) -> (u16, String) {
        let mut g = self.inner.lock().unwrap();
        g.requests.push(format!("POST /v2/reattest/{nonce}"));
        if !g.reattest_supported {
            return error_body(400);
        }
        let (head, used) = {
            let d = self.dest.lock().unwrap();
            (d.head(), d.used_nonce(nonce))
        };
        if used {
            return error_body(400);
        }
        let Some(a) = g
            .attested
            .values()
            .flatten()
            .find(|a| a.nonce == nonce)
            .cloned()
        else {
            return error_body(404);
        };
        let m = MessageV2::decode(&a.message).unwrap();
        let pre_finality = m.finality_threshold_executed < FINALITY_THRESHOLD_FINALIZED;
        // Expired for a relay in the next block, as the contract judges it.
        let expired = a.expiration_block != 0 && a.expiration_block <= head + 1;
        let renews_live = g.reattest_renews_live && a.expiration_block != 0;
        if !pre_finality && !expired && !renews_live {
            return error_body(400);
        }
        let new_expiration = (expired || renews_live).then(|| head + g.expiry_blocks.max(1));
        g.reattest_queue.push(QueuedReattest {
            nonce,
            finalize: pre_finality,
            new_expiration,
        });
        let nonce_s = if g.reattest_nonce_decimal {
            U256::from_be_bytes(nonce.0).to_string()
        } else {
            nonce.to_string()
        };
        (
            200,
            json!({
                "message": "Re-attestation successfully requested for nonce.",
                "nonce": nonce_s
            })
            .to_string(),
        )
    }
}

#[async_trait]
impl AttestationApi for IrisStub {
    async fn messages(
        &self,
        source_domain: u32,
        tx_hash: B256,
    ) -> Result<MessagesAnswer, AttestationError> {
        let (status, body) = self.http_get_messages(source_domain, tx_hash);
        parse_messages_response(status, &body, source_domain, tx_hash)
    }

    async fn reattest(&self, nonce: B256) -> Result<ReattestResponse, AttestationError> {
        let (status, body) = self.http_reattest(nonce);
        let r = parse_reattest_response(status, &body)?;
        if !r.is_for(nonce) {
            return Err(AttestationError::Malformed(
                "re-attestation answered for another nonce".into(),
            ));
        }
        Ok(r)
    }
}
