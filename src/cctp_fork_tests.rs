//! F-005 T-005-11: a **read-only** fork test against the deployed CCTP V2
//! contracts on Base and Polygon mainnet (`features/F-005-cctp-burn/plan.md`,
//! "A read-only fork test"). It is `#[ignore]`d, so CI never depends on the
//! network. Run it with:
//!
//! ```text
//! cargo test --lib cctp_fork -- --ignored --nocapture
//! ```
//!
//! **Read-only.** It makes JSON-RPC reads only (`eth_chainId`,
//! `eth_blockNumber`, `eth_getBlockByNumber` for timestamps, `eth_call`,
//! `eth_getCode`, `eth_getLogs`, `eth_getTransactionReceipt`) and, unless turned off, two `GET` requests to
//! Circle's public attestation API. It signs nothing, sends nothing, holds no
//! key and loads no mnemonic.
//!
//! **Environment** (all optional):
//! - `CCTP_FORK_BASE_RPC`, `CCTP_FORK_POLYGON_RPC`: the endpoints (public
//!   defaults below; each must allow `eth_getLogs` over
//!   `CCTP_FORK_LOG_RANGE` blocks, default 10,000).
//! - `CCTP_FORK_BURN_TX`: a Base burn to check instead of searching for one.
//! - `CCTP_FORK_IRIS`: the attestation API's base URL, or `off`.
//!
//! **What it checks**, with evmhot's own code wherever there is some:
//! 1. The chains and the code at every contract address.
//! 2. The sweeper's pre-burn reads (`read_cctp`: `localMessageTransmitter`,
//!    `localDomain` on both transmitters, `localMinter`,
//!    `burnLimitsPerMessage`, `remoteTokenMessengers`, `getMinFeeAmount` with a
//!    revert read as zero, the destination messenger's `localMinter` and
//!    `getLocalToken`) and `check_pre_burn` on them, for the repository's
//!    valid `cctp_burn` fixture (Base USDC to Polygon USDC).
//! 3. A real, recent standard (2000) Base-to-Polygon burn, found with bounded
//!    `eth_getLogs` on the messenger: `DepositForBurn`'s layout, the
//!    `MessageSent` message decoded as `MessageV2`/`BurnMessageV2`, and the
//!    sweeper's burn receipt check (`evaluate_burn_receipt`).
//! 4. Its mint on Polygon, found by `MessageReceived` (indexed `nonce` and
//!    `finalityThresholdExecuted`): the log order of the real receipt, the
//!    token's `Transfer(0x0 -> recipient)`, `usedNonces`, and the mint check
//!    (`evaluate_mint_receipt`) on a part built from the real burn.
//! 5. The message's `expirationBlock` on chain, and what Iris answers for the
//!    burn and for a transaction it has not indexed (parsed by evmhot's own
//!    parser).

use crate::attestation::{AttestationApi, MessagesAnswer};
use crate::attestation_client::{matches_burn, IrisClient};
use crate::cctp::{check_pre_burn, MinFee, PreBurnVerdict, ReadOutcome};
use crate::cctp_abi::{
    address_to_bytes32, bytes32_to_address, BurnMessageV2, IErc20, IMessageTransmitterV2,
    ITokenMessengerV2, MessageV2, BURN_BODY_VERSION, FINALITY_THRESHOLD_FINALIZED, MESSAGE_VERSION,
};
use crate::config::{parse_chains_toml, SweepTarget};
use crate::db::{AttestationRecord, BurnRecord, CctpParams, CctpPart, PartState};
use crate::sweeper::cctp_leg_for_tests::{accepted, pre_burn_reads, Expect};
use crate::sweeper::mint_leg_for_tests::{evaluate_mint_receipt, MintExpectations, MintVerdict};
use crate::test_support::http_provider_boxed;
use alloy::network::TransactionBuilder;
use alloy::primitives::{address, keccak256, Address, Bytes, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{BlockNumberOrTag, Filter, Log, TransactionReceipt, TransactionRequest};
use alloy::sol_types::{SolCall, SolEvent};
use alloy::transports::BoxTransport;
use std::str::FromStr;

const BASE_RPC: &str = "https://base-rpc.publicnode.com";
const POLYGON_RPC: &str = "https://polygon-bor-rpc.publicnode.com";
const IRIS: &str = "https://iris-api.circle.com";

const BASE_CHAIN_ID: u64 = 8453;
const POLYGON_CHAIN_ID: u64 = 137;
const BASE_DOMAIN: u32 = 6;
const POLYGON_DOMAIN: u32 = 7;

/// CCTP V2, the same address on both networks.
const MESSENGER: Address = address!("28b5a0e9c621a5badaa536219b3a228c8168cf5d");
const TRANSMITTER: Address = address!("81d40f21f12a8f0e3252bccb954d722d4c464b64");
const MINTER: Address = address!("fd78ee919681417d192449715b2594ab58f5d002");
const BASE_USDC: Address = address!("833589fcd6edb6e08f4c7c32d4f71b54bda02913");
const POLYGON_USDC: Address = address!("3c499c542cef5e3811e1192ce70d8cc03d5c3359");

/// Burns younger than this are skipped: their mint may not exist yet.
const MIN_AGE_SECS: u64 = 60 * 60;
/// Ranges searched back for a burn, at most (Base makes a block about every
/// 0.2 s, so 10,000 blocks are about half an hour).
const MAX_BURN_RANGES: u64 = 24;
/// How long after a burn its mint is looked for on Polygon.
const MINT_WINDOW_SECS: u64 = 3 * 60 * 60;
/// Burns tried, newest first, until one's mint is found.
const MAX_BURNS_TRIED: usize = 5;

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn log_range() -> u64 {
    env_or("CCTP_FORK_LOG_RANGE", "10000")
        .parse()
        .expect("CCTP_FORK_LOG_RANGE is a number")
}

/// A network's head, its timestamp and its seconds per block (measured over
/// the last 100,000 blocks): block times are read, never assumed.
struct Timing {
    head: u64,
    head_ts: u64,
    secs_per_block: f64,
}

async fn timestamp(p: &RootProvider<BoxTransport>, n: u64) -> u64 {
    p.get_block_by_number(BlockNumberOrTag::Number(n), false)
        .await
        .unwrap_or_else(|e| panic!("block {n}: {e}"))
        .unwrap_or_else(|| panic!("no block {n}"))
        .header
        .timestamp
}

async fn timing(p: &RootProvider<BoxTransport>) -> Timing {
    const SPAN: u64 = 100_000;
    let head = p.get_block_number().await.unwrap();
    let head_ts = timestamp(p, head).await;
    let old_ts = timestamp(p, head - SPAN).await;
    Timing {
        head,
        head_ts,
        secs_per_block: (head_ts - old_ts) as f64 / SPAN as f64,
    }
}

impl Timing {
    /// About the block made at `ts` (never above the head).
    fn block_at(&self, ts: u64) -> u64 {
        let back = (self.head_ts.saturating_sub(ts) as f64 / self.secs_per_block) as u64;
        self.head.saturating_sub(back)
    }
}

fn is(log: &Log, address: Address, topic: B256) -> bool {
    log.address() == address && log.topics().first() == Some(&topic)
}

fn decode<E: SolEvent>(log: &Log) -> E {
    E::decode_raw_log(log.topics().iter().copied(), &log.data().data, true)
        .unwrap_or_else(|e| panic!("{} does not decode: {e}", E::SIGNATURE))
}

/// What a log is, for the order of a receipt.
fn name_of(log: &Log, token: Address, messenger: Address) -> String {
    let t = log.topics().first().copied().unwrap_or_default();
    let n = if log.address() == token && t == IErc20::Transfer::SIGNATURE_HASH {
        let tr: IErc20::Transfer = decode(log);
        format!("Transfer({} -> {})", tr.from, tr.to)
    } else if log.address() == token && t == IErc20::Mint::SIGNATURE_HASH {
        "Mint".into()
    } else if log.address() == token && t == IErc20::Burn::SIGNATURE_HASH {
        "Burn".into()
    } else if log.address() == messenger && t == ITokenMessengerV2::MintAndWithdraw::SIGNATURE_HASH
    {
        "MintAndWithdraw".into()
    } else if log.address() == messenger && t == ITokenMessengerV2::DepositForBurn::SIGNATURE_HASH {
        "DepositForBurn".into()
    } else if log.address() == TRANSMITTER
        && t == IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH
    {
        "MessageReceived".into()
    } else if log.address() == TRANSMITTER
        && t == IMessageTransmitterV2::MessageSent::SIGNATURE_HASH
    {
        "MessageSent".into()
    } else {
        format!("other({})", log.address())
    };
    format!("{}:{n}", log.log_index.unwrap_or_default())
}

async fn call<C: SolCall>(p: &RootProvider<BoxTransport>, to: Address, c: C) -> C::Return {
    let req = TransactionRequest::default()
        .with_to(to)
        .with_input(c.abi_encode());
    let out = p
        .call(&req)
        .await
        .unwrap_or_else(|e| panic!("eth_call {} at {to}: {e}", C::SIGNATURE));
    C::abi_decode_returns(&out, true).unwrap_or_else(|e| panic!("{}: {e}", C::SIGNATURE))
}

async fn receipt(p: &RootProvider<BoxTransport>, tx: B256) -> Result<TransactionReceipt, String> {
    p.get_transaction_receipt(tx)
        .await
        .map_err(|e| format!("receipt of {tx}: {e}"))?
        .ok_or_else(|| format!("no receipt for {tx}"))
}

/// The repository's valid `cctp_burn` fixture: Base USDC burned to Polygon
/// USDC through the deployed contracts (its recipient is a placeholder).
fn fixture_target() -> SweepTarget {
    let chains = parse_chains_toml(include_str!("../tests/fixtures/cctp_burn/valid.toml"))
        .expect("the valid fixture loads");
    let t = chains[0].token_targets.values().next().unwrap().clone();
    let c = t.cctp.as_ref().unwrap();
    assert_eq!(
        (
            c.token_messenger,
            c.message_transmitter,
            c.destination_token
        ),
        (MESSENGER, TRANSMITTER, POLYGON_USDC)
    );
    t
}

/// A real burn and what our code read from it.
struct Burn {
    tx: B256,
    block: u64,
    event: ITokenMessengerV2::DepositForBurn,
    message: MessageV2,
    body: BurnMessageV2,
    record: BurnRecord,
}

/// Standard (2000) USDC burns from Base to Polygon with no destination
/// caller, no hook and no fee (what evmhot sends), newest first.
async fn find_burns(base: &RootProvider<BoxTransport>) -> Vec<(u64, B256)> {
    if let Ok(tx) = std::env::var("CCTP_FORK_BURN_TX") {
        let tx = B256::from_str(tx.trim()).expect("CCTP_FORK_BURN_TX is a hash");
        let r = receipt(base, tx).await.unwrap();
        return vec![(r.block_number.unwrap(), tx)];
    }
    let t = timing(base).await;
    println!("Base: head {}, {:.2} s per block", t.head, t.secs_per_block);
    let range = log_range();
    let mut to = t.block_at(t.head_ts - MIN_AGE_SECS);
    let mut found = Vec::new();
    for _ in 0..MAX_BURN_RANGES {
        let from = to + 1 - range;
        let filter = Filter::new()
            .address(MESSENGER)
            .event_signature(ITokenMessengerV2::DepositForBurn::SIGNATURE_HASH)
            .topic1(address_to_bytes32(BASE_USDC))
            .topic3(B256::from(U256::from(FINALITY_THRESHOLD_FINALIZED)))
            .from_block(from)
            .to_block(to);
        let logs = base
            .get_logs(&filter)
            .await
            .unwrap_or_else(|e| panic!("DepositForBurn logs {from}..={to}: {e}"));
        let mut here: Vec<(u64, B256)> = logs
            .iter()
            .filter_map(|l| {
                let ev: ITokenMessengerV2::DepositForBurn = decode(l);
                (ev.destinationDomain == POLYGON_DOMAIN
                    && ev.destinationCaller.is_zero()
                    && ev.hookData.is_empty()
                    && ev.maxFee.is_zero())
                .then(|| (l.block_number.unwrap(), l.transaction_hash.unwrap()))
            })
            .collect();
        println!(
            "Base {from}..={to}: {} standard USDC burns, {} to Polygon as evmhot sends them",
            logs.len(),
            here.len()
        );
        here.reverse();
        found.extend(here);
        if found.len() >= MAX_BURNS_TRIED {
            break;
        }
        to = from - 1;
    }
    found.truncate(MAX_BURNS_TRIED);
    assert!(
        !found.is_empty(),
        "no standard Base-to-Polygon burn in {} blocks; set CCTP_FORK_BURN_TX",
        range * MAX_BURN_RANGES
    );
    found
}

/// Reads one burn and runs the sweeper's burn receipt check on it.
async fn check_burn(
    base: &RootProvider<BoxTransport>,
    tx: B256,
    minter: Address,
    source_transmitter: Address,
    destination_messenger: B256,
) -> Burn {
    let r = receipt(base, tx).await.unwrap();
    assert!(r.inner.status(), "{tx} reverted");
    let logs = r.inner.logs();
    let order: Vec<String> = logs
        .iter()
        .map(|l| name_of(l, BASE_USDC, MESSENGER))
        .collect();
    println!("burn {tx} logs: {}", order.join(", "));

    let burns: Vec<&Log> = logs
        .iter()
        .filter(|l| {
            is(
                l,
                MESSENGER,
                ITokenMessengerV2::DepositForBurn::SIGNATURE_HASH,
            )
        })
        .collect();
    assert_eq!(burns.len(), 1);
    let event: ITokenMessengerV2::DepositForBurn = decode(burns[0]);
    // The order the fake chain plays: the pull into the minter, the burn, the
    // message, then DepositForBurn.
    let at = |f: &dyn Fn(&Log) -> bool| {
        logs.iter()
            .position(f)
            .unwrap_or_else(|| panic!("{tx}: a log is missing"))
    };
    let transfer = |from: Address, to: Address| {
        move |l: &Log| {
            is(l, BASE_USDC, IErc20::Transfer::SIGNATURE_HASH) && {
                let t: IErc20::Transfer = decode(l);
                t.from == from && t.to == to && t.value == event.amount
            }
        }
    };
    let order = [
        at(&transfer(event.depositor, minter)),
        at(&|l: &Log| {
            is(l, BASE_USDC, IErc20::Burn::SIGNATURE_HASH)
                && decode::<IErc20::Burn>(l).burner == minter
        }),
        at(&transfer(minter, Address::ZERO)),
        at(&|l: &Log| {
            is(
                l,
                source_transmitter,
                IMessageTransmitterV2::MessageSent::SIGNATURE_HASH,
            )
        }),
        at(&|l: &Log| {
            is(
                l,
                MESSENGER,
                ITokenMessengerV2::DepositForBurn::SIGNATURE_HASH,
            )
        }),
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{tx}: {order:?}");
    let sent: Vec<&Log> = logs
        .iter()
        .filter(|l| {
            is(
                l,
                source_transmitter,
                IMessageTransmitterV2::MessageSent::SIGNATURE_HASH,
            )
        })
        .collect();
    assert_eq!(sent.len(), 1);
    let sent: IMessageTransmitterV2::MessageSent = decode(sent[0]);
    let message = MessageV2::decode(&sent.message).unwrap();
    let body = BurnMessageV2::decode(&message.body).unwrap();

    // MessageV2 and BurnMessageV2 as the source emits them.
    assert_eq!(message.version, MESSAGE_VERSION);
    assert_eq!(message.source_domain, BASE_DOMAIN);
    assert_eq!(message.destination_domain, POLYGON_DOMAIN);
    assert!(message.nonce.is_zero(), "the source leaves the nonce zero");
    assert_eq!(message.sender, address_to_bytes32(MESSENGER));
    assert_eq!(message.recipient, event.destinationTokenMessenger);
    assert_eq!(message.recipient, destination_messenger);
    assert_eq!(message.destination_caller, event.destinationCaller);
    assert_eq!(message.min_finality_threshold, event.minFinalityThreshold);
    assert_eq!(message.finality_threshold_executed, 0);
    assert_eq!(body.version, BURN_BODY_VERSION);
    assert_eq!(body.burn_token, address_to_bytes32(event.burnToken));
    assert_eq!(body.mint_recipient, event.mintRecipient);
    assert_eq!(body.amount, event.amount);
    assert_eq!(body.message_sender, address_to_bytes32(event.depositor));
    assert_eq!(body.max_fee, event.maxFee);
    assert!(body.fee_executed.is_zero() && body.expiration_block.is_zero());
    assert_eq!(body.hook_data, event.hookData);
    assert_eq!(
        message.encode(),
        sent.message.to_vec(),
        "re-encoding gives the bytes back"
    );

    // The sweeper's own burn receipt check, for a burn sent as evmhot sends it.
    let want = Expect {
        token: BASE_USDC,
        messenger: MESSENGER,
        depositor: event.depositor,
        amount: event.amount,
        mint_recipient: event.mintRecipient,
        source_domain: BASE_DOMAIN,
        destination_domain: POLYGON_DOMAIN,
        destination_messenger,
        max_fee: U256::ZERO,
        min_finality_threshold: FINALITY_THRESHOLD_FINALIZED,
        minter,
        source_transmitter,
    };
    let record = accepted(&r, &want, 1).unwrap_or_else(|why| panic!("burn check of {tx}: {why}"));
    assert_eq!(record.message, sent.message.to_string());
    Burn {
        tx,
        block: r.block_number.unwrap(),
        event,
        message,
        body,
        record,
    }
}

/// The `MessageReceived` on Polygon of a burn, found by its body (the nonce
/// is not on the source), searched from about when the burn was made.
async fn find_received(
    base: &RootProvider<BoxTransport>,
    polygon: &RootProvider<BoxTransport>,
    burn: &Burn,
) -> Option<Log> {
    let burn_ts = timestamp(base, burn.block).await;
    let t = timing(polygon).await;
    println!(
        "Polygon: head {}, {:.2} s per block",
        t.head, t.secs_per_block
    );
    let range = log_range().min(5_000);
    // From a little before the burn (the estimate is rough) to a few hours on.
    let mut from = t.block_at(burn_ts.saturating_sub(10 * 60));
    let end = t.block_at(burn_ts + MINT_WINDOW_SECS);
    while from <= end {
        let to = (from + range - 1).min(end);
        let filter = Filter::new()
            .address(TRANSMITTER)
            .event_signature(IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH)
            .topic3(B256::from(U256::from(FINALITY_THRESHOLD_FINALIZED)))
            .from_block(from)
            .to_block(to);
        let logs = polygon
            .get_logs(&filter)
            .await
            .unwrap_or_else(|e| panic!("MessageReceived logs {from}..={to}: {e}"));
        for l in logs {
            let ev: IMessageTransmitterV2::MessageReceived = decode(&l);
            if ev.sourceDomain != BASE_DOMAIN || ev.sender != address_to_bytes32(MESSENGER) {
                continue;
            }
            let Ok(b) = BurnMessageV2::decode(&ev.messageBody) else {
                continue;
            };
            let w = &burn.body;
            if b.burn_token == w.burn_token
                && b.mint_recipient == w.mint_recipient
                && b.amount == w.amount
                && b.message_sender == w.message_sender
                && b.max_fee == w.max_fee
                && b.hook_data == w.hook_data
            {
                return Some(l);
            }
        }
        from = to + 1;
    }
    None
}

/// The expiry of every standard and fast message received on Polygon in a
/// range, for the record: (finality executed, expiry zero?) -> count.
async fn expiry_census(polygon: &RootProvider<BoxTransport>, around: u64) {
    let range = log_range();
    let head = polygon.get_block_number().await.unwrap();
    let to = (around + range / 2).min(head);
    let from = to.saturating_sub(range - 1);
    let filter = Filter::new()
        .address(TRANSMITTER)
        .event_signature(IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH)
        .from_block(from)
        .to_block(to);
    let logs = polygon.get_logs(&filter).await.unwrap();
    let mut counts: std::collections::BTreeMap<(u32, &str), usize> = Default::default();
    let mut example: Option<(B256, u64, U256)> = None;
    for l in &logs {
        let ev: IMessageTransmitterV2::MessageReceived = decode(l);
        let kind = match BurnMessageV2::decode(&ev.messageBody) {
            Ok(b) if b.expiration_block.is_zero() => "expirationBlock 0",
            Ok(b) => {
                if example.is_none() && ev.finalityThresholdExecuted < 2000 {
                    example = Some((
                        l.transaction_hash.unwrap(),
                        l.block_number.unwrap(),
                        b.expiration_block,
                    ));
                }
                "expirationBlock > 0"
            }
            Err(_) => "not a burn body",
        };
        *counts
            .entry((ev.finalityThresholdExecuted, kind))
            .or_default() += 1;
    }
    println!("Polygon MessageReceived {from}..={to}, by finality executed: {counts:?}");
    if let Some((tx, block, exp)) = example {
        println!("  e.g. a fast message: {tx} at block {block}, expirationBlock {exp}");
    }
    for ((finality, kind), n) in counts {
        if finality >= FINALITY_THRESHOLD_FINALIZED && kind == "expirationBlock > 0" {
            panic!("{n} standard messages carry an expiry: revisit plan.md");
        }
    }
}

#[tokio::test]
#[ignore = "network: reads Base and Polygon mainnet and Circle's API; read-only"]
async fn cctp_fork_the_deployed_contracts_match_evmhots_code() {
    let base = http_provider_boxed(&env_or("CCTP_FORK_BASE_RPC", BASE_RPC));
    let polygon = http_provider_boxed(&env_or("CCTP_FORK_POLYGON_RPC", POLYGON_RPC));

    // 1. The networks, and code at every address.
    assert_eq!(base.get_chain_id().await.unwrap(), BASE_CHAIN_ID);
    assert_eq!(polygon.get_chain_id().await.unwrap(), POLYGON_CHAIN_ID);
    for (p, name, a) in [
        (&base, "Base", MESSENGER),
        (&base, "Base", TRANSMITTER),
        (&base, "Base", MINTER),
        (&base, "Base", BASE_USDC),
        (&polygon, "Polygon", MESSENGER),
        (&polygon, "Polygon", TRANSMITTER),
        (&polygon, "Polygon", MINTER),
        (&polygon, "Polygon", POLYGON_USDC),
    ] {
        let code = p.get_code_at(a).await.unwrap();
        assert!(!code.is_empty(), "no code at {a} on {name}");
    }

    // 2. The sweeper's pre-burn reads and check, on the fixture's target.
    let target = fixture_target();
    let cctp = target.cctp.as_ref().unwrap();
    let (reads, source_transmitter, destination_messenger) =
        pre_burn_reads(&base, &polygon, BASE_USDC, cctp, target.max)
            .await
            .unwrap_or_else(|why| panic!("pre-burn reads: {why}"));
    println!("pre-burn reads: {reads:?}");
    assert_eq!(reads.source_local_domain, BASE_DOMAIN);
    assert_eq!(reads.destination_local_domain, POLYGON_DOMAIN);
    assert_eq!(reads.local_minter, MINTER);
    assert!(reads.burn_limit >= target.max.unwrap(), "{reads:?}");
    assert_eq!(reads.destination_local_token, POLYGON_USDC);
    assert_eq!(source_transmitter, TRANSMITTER);
    assert_eq!(destination_messenger, address_to_bytes32(MESSENGER));
    match &reads.min_fee {
        MinFee::Amount(fee) => println!("getMinFeeAmount({}) = {fee}", target.max.unwrap()),
        MinFee::Reverted => println!("getMinFeeAmount reverted (read as zero)"),
    }
    assert_eq!(
        check_pre_burn(cctp, target.max.unwrap(), &ReadOutcome::Read(reads.clone())),
        PreBurnVerdict::Agrees
    );
    // Polygon's minter maps Polygon USDC back to Base's (the reverse leg).
    let back = call(
        &polygon,
        MINTER,
        crate::cctp_abi::ITokenMinterV2::getLocalTokenCall {
            remoteDomain: BASE_DOMAIN,
            remoteToken: address_to_bytes32(BASE_USDC),
        },
    )
    .await
    ._0;
    assert_eq!(back, POLYGON_USDC);

    // 3 and 4. A real burn and its mint.
    let mut checked = None;
    for (block, tx) in find_burns(&base).await {
        println!("trying burn {tx} (Base block {block})");
        let burn = check_burn(
            &base,
            tx,
            reads.local_minter,
            source_transmitter,
            destination_messenger,
        )
        .await;
        match find_received(&base, &polygon, &burn).await {
            Some(l) => {
                checked = Some((burn, l));
                break;
            }
            None => println!("  no MessageReceived found for it on Polygon yet"),
        }
    }
    let (burn, received_log) = checked.expect("a burn whose mint was found");
    let received: IMessageTransmitterV2::MessageReceived = decode(&received_log);
    let mint_tx = received_log.transaction_hash.unwrap();
    let received_body = BurnMessageV2::decode(&received.messageBody).unwrap();
    println!(
        "burn {} (Base block {}, {} USDC units to {}) minted by {mint_tx} (Polygon block {}), nonce {}",
        burn.tx,
        burn.block,
        burn.event.amount,
        bytes32_to_address(burn.event.mintRecipient),
        received_log.block_number.unwrap(),
        received.nonce
    );
    // MessageReceived's indexed fields: caller, nonce, finality executed.
    assert_eq!(
        received_log.topics()[1],
        address_to_bytes32(received.caller)
    );
    assert_eq!(received_log.topics()[2], received.nonce);
    assert_eq!(
        received.finalityThresholdExecuted,
        FINALITY_THRESHOLD_FINALIZED
    );
    assert!(!received.nonce.is_zero());
    println!(
        "received body: feeExecuted {}, expirationBlock {}",
        received_body.fee_executed, received_body.expiration_block
    );
    assert!(
        received_body.expiration_block.is_zero(),
        "a standard message carries an expiry: revisit plan.md"
    );
    // usedNonces marks it used.
    let used = call(
        &polygon,
        TRANSMITTER,
        IMessageTransmitterV2::usedNoncesCall {
            nonce: received.nonce,
        },
    )
    .await
    ._0;
    assert_eq!(used, U256::from(1u8), "usedNonces of a received nonce");

    // The mint receipt: order of its logs, and the mint check.
    let mint_receipt = receipt(&polygon, mint_tx).await.unwrap();
    let order: Vec<String> = mint_receipt
        .inner
        .logs()
        .iter()
        .map(|l| name_of(l, POLYGON_USDC, MESSENGER))
        .collect();
    println!("mint {mint_tx} logs: {}", order.join(", "));
    let recipient = bytes32_to_address(burn.event.mintRecipient);
    let logs = mint_receipt.inner.logs();
    let at = |f: &dyn Fn(&Log) -> bool| logs.iter().position(f);
    let received_at = at(&|l| {
        is(
            l,
            TRANSMITTER,
            IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH,
        ) && decode::<IMessageTransmitterV2::MessageReceived>(l).nonce == received.nonce
    })
    .unwrap();
    let start = logs[..received_at]
        .iter()
        .rposition(|l| {
            is(
                l,
                TRANSMITTER,
                IMessageTransmitterV2::MessageReceived::SIGNATURE_HASH,
            )
        })
        .map_or(0, |i| i + 1);
    let segment = &logs[start..received_at];
    let pos = |f: &dyn Fn(&Log) -> bool| segment.iter().position(f).map(|i| i + start);
    let mint_at = pos(&|l| is(l, POLYGON_USDC, IErc20::Mint::SIGNATURE_HASH));
    let transfer_at = pos(&|l| {
        is(l, POLYGON_USDC, IErc20::Transfer::SIGNATURE_HASH) && {
            let t: IErc20::Transfer = decode(l);
            t.from == Address::ZERO && t.to == recipient
        }
    })
    .expect("USDC emits Transfer(0x0 -> recipient) on the mint");
    let withdraw_at = pos(&|l| {
        is(
            l,
            MESSENGER,
            ITokenMessengerV2::MintAndWithdraw::SIGNATURE_HASH,
        )
    })
    .expect("MintAndWithdraw inside the message's call");
    println!(
        "inside the message's call: Mint at {mint_at:?}, Transfer(0x0 -> recipient) at {transfer_at}, MintAndWithdraw at {withdraw_at}, MessageReceived at {received_at}"
    );
    let mint_at = mint_at.expect("USDC emits Mint on the mint");
    assert!(mint_at < transfer_at && transfer_at < withdraw_at && withdraw_at < received_at);
    let transfer: IErc20::Transfer = decode(&logs[transfer_at]);
    assert_eq!(
        transfer.value,
        burn.event.amount - received_body.fee_executed
    );
    let minted: IErc20::Mint = decode(&logs[mint_at]);
    assert_eq!(
        (minted.minter, minted.to, minted.amount),
        (MINTER, recipient, transfer.value)
    );
    let withdraw: ITokenMessengerV2::MintAndWithdraw = decode(&logs[withdraw_at]);
    assert_eq!(
        (withdraw.mintRecipient, withdraw.amount, withdraw.mintToken),
        (recipient, transfer.value, POLYGON_USDC)
    );

    // The attested message, as Circle signs it: the burn's message with the
    // nonce and finality executed in the header, and the fee executed and
    // expiry in the body, as the destination received them.
    let mut attested = burn.message.clone();
    attested.nonce = received.nonce;
    attested.finality_threshold_executed = received.finalityThresholdExecuted;
    let mut attested_body = burn.body.clone();
    attested_body.fee_executed = received_body.fee_executed;
    attested_body.expiration_block = received_body.expiration_block;
    assert_eq!(attested_body.encode(), received.messageBody.to_vec());
    attested.body = Bytes::from(attested_body.encode());
    let attested_bytes = Bytes::from(attested.encode());

    // A part built from the real burn, and the mint check on the real receipt.
    let part = CctpPart {
        id: 1,
        chain: "base".into(),
        deposit_key: format!("{}:1", burn.tx),
        part_index: 0,
        amount: burn.event.amount.to_string(),
        state: PartState::Attested,
        burn_intent_id: 1,
        dest_head: received_log.block_number.unwrap() - 1,
        params: CctpParams {
            token_messenger: MESSENGER.to_string(),
            message_transmitter: TRANSMITTER.to_string(),
            destination: "polygon".into(),
            destination_token: POLYGON_USDC.to_string(),
            mint_recipient: recipient.to_string(),
            source_domain: BASE_DOMAIN,
            destination_domain: POLYGON_DOMAIN,
            attestation_url: IRIS.into(),
            min_finality_threshold: FINALITY_THRESHOLD_FINALIZED,
            max_fee: "0".into(),
        },
        burn: Some(burn.record.clone()),
        attestation: Some(AttestationRecord {
            message: attested_bytes.to_string(),
            message_hash: keccak256(&attested_bytes).to_string(),
            nonce: received.nonce.to_string(),
            expiration_block: 0,
            attestation: "0x".into(),
        }),
        reattestations: 0,
        mint: None,
    };
    let want = MintExpectations::of(&part).expect("the part holds together");
    let height = mint_receipt.block_number.unwrap();
    match evaluate_mint_receipt(&mint_receipt, &want, height) {
        MintVerdict::Passed(m) => {
            println!("evaluate_mint_receipt: passed, {m:?}");
            assert_eq!(m.tx_hash, mint_tx.to_string());
            assert_eq!(m.log_index, logs[transfer_at].log_index.unwrap());
            assert_eq!(m.amount, transfer.value.to_string());
        }
        other => panic!("the real mint does not pass the mint check: {other:?}"),
    }
    assert_eq!(
        evaluate_mint_receipt(&mint_receipt, &want, height - 1),
        MintVerdict::NotYet
    );

    // 5. Every message received on Polygon around the mint, by expiry.
    expiry_census(&polygon, received_log.block_number.unwrap()).await;

    // Iris: the burn's message, and a transaction it has not indexed.
    let iris_url = env_or("CCTP_FORK_IRIS", IRIS);
    if iris_url == "off" {
        println!("Iris not asked (CCTP_FORK_IRIS=off)");
        return;
    }
    let iris = IrisClient::new(&iris_url).unwrap();
    let answer = iris
        .messages(BASE_DOMAIN, burn.tx)
        .await
        .unwrap_or_else(|e| panic!("Iris for {}: {e}", burn.tx));
    let MessagesAnswer::Messages(list) = answer else {
        panic!("Iris has no message for {}", burn.tx);
    };
    assert_eq!(list.len(), 1);
    let m = &list[0];
    let complete = m.complete.as_ref().expect("complete");
    println!(
        "Iris: status {:?}, expirationBlock {:?}, delayReason {:?}, destinationMintTxHash {:?}",
        m.status, complete.expiration_block, m.delay_reason, m.destination_mint_tx_hash
    );
    let sent = alloy::primitives::hex::decode(&burn.record.message).unwrap();
    matches_burn(&sent, complete).expect("Iris's message is the burn's");
    assert_eq!(complete.nonce, received.nonce);
    assert_eq!(complete.expiration_block, Some(0));
    assert_eq!(
        complete.message, attested_bytes,
        "Iris's message is the one received"
    );
    if let Some(h) = m.destination_mint_tx_hash {
        assert_eq!(h, mint_tx);
    }
    let unknown = B256::from(keccak256(format!("evmhot fork test {}", burn.tx)));
    let answer = iris.messages(BASE_DOMAIN, unknown).await;
    println!("Iris for an unindexed transaction {unknown}: {answer:?}");
    assert_eq!(answer, Ok(MessagesAnswer::Pending));
}
