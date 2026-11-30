//! The fake CCTP world of `fake_cctp.rs`, exercised directly: these tests
//! prove the fakes behave the way Circle's V2 contracts and API do (as far as
//! `cctp_abi.rs` and `attestation.rs` say), so the tests of the later F-005
//! tasks can lean on them.

use super::cctp_abi::*;
use super::fake_cctp::*;
use crate::attestation::{AttestationApi, AttestationError, AttestationStatus, MessagesAnswer};
use alloy::primitives::{Address, Bytes, B256, U256};
use alloy::providers::Provider;
use alloy::sol_types::{SolCall, SolEvent, SolValue};
use serde_json::{json, Value};
use std::sync::Arc;

const ONE_USDC: u128 = 1_000_000;

struct World {
    src: SharedCctp,
    dst: SharedCctp,
    iris: Arc<IrisStub>,
    user: Address,
    recipient: Address,
    relayer: Address,
    other: Address,
}

impl World {
    fn new() -> Self {
        let (s, d) = CctpChain::pair();
        let (src, dst) = (s.share(), d.share());
        let w = Self {
            iris: IrisStub::new(src.clone(), dst.clone()),
            src,
            dst,
            user: Address::repeat_byte(0xd1),
            recipient: Address::repeat_byte(0x99),
            relayer: Address::repeat_byte(0xe1),
            other: Address::repeat_byte(0xe2),
        };
        w.src.lock().unwrap().fund_token(w.user, 100 * ONE_USDC);
        w
    }

    fn src_token(&self) -> Address {
        self.src.lock().unwrap().dep.token
    }

    /// An approve and a burn from `user`, mined in two blocks. Returns the burn's hash.
    fn burn_with(&self, amount: u128, max_fee: u128, finality: u32) -> B256 {
        let mut s = self.src.lock().unwrap();
        let (token, messenger) = (s.dep.token, s.dep.messenger);
        if s.token_allowance(self.user, messenger) < U256::from(amount) {
            s.inject(
                self.user,
                token,
                IErc20::approveCall {
                    spender: messenger,
                    value: U256::MAX,
                }
                .abi_encode(),
            );
            s.mine();
        }
        let hash = s.inject(
            self.user,
            messenger,
            ITokenMessengerV2::depositForBurnCall {
                amount: U256::from(amount),
                destinationDomain: DEST_DOMAIN,
                mintRecipient: address_to_bytes32(self.recipient),
                burnToken: token,
                destinationCaller: B256::ZERO,
                maxFee: U256::from(max_fee),
                minFinalityThreshold: finality,
            }
            .abi_encode(),
        );
        s.mine();
        hash
    }

    fn burn(&self, amount: u128) -> B256 {
        self.burn_with(amount, 0, 2000)
    }

    /// The attested message of a burn, through the trait.
    async fn attest(&self, burn: B256) -> (Bytes, Bytes, B256, u64) {
        let MessagesAnswer::Messages(m) = self.iris.messages(SOURCE_DOMAIN, burn).await.unwrap()
        else {
            panic!("pending");
        };
        let c = m[0].complete.as_ref().expect("complete");
        (
            c.message.clone(),
            c.attestation.clone(),
            c.nonce,
            c.expiration_block.unwrap(),
        )
    }

    fn relay_call(m: &Bytes, a: &Bytes) -> Vec<u8> {
        IMessageTransmitterV2::receiveMessageCall {
            message: m.clone(),
            attestation: a.clone(),
        }
        .abi_encode()
    }

    /// Relays from `from` and mines a block. Returns the transaction.
    fn relay(&self, from: Address, m: &Bytes, a: &Bytes) -> B256 {
        let mut d = self.dst.lock().unwrap();
        let t = d.dep.transmitter;
        let h = d.inject(from, t, Self::relay_call(m, a));
        d.mine();
        h
    }

    fn dst_ok(&self, tx: B256) -> bool {
        self.dst.lock().unwrap().tx_success(tx).expect("mined")
    }

    fn dst_reason(&self, tx: B256) -> String {
        self.dst
            .lock()
            .unwrap()
            .tx_revert_reason(tx)
            .unwrap_or_default()
    }
}

fn eth_call(chain: &SharedCctp, to: Address, data: Vec<u8>) -> Result<Vec<u8>, String> {
    let r = chain.lock().unwrap().handle(
        "eth_call",
        &json!([{"to": to.to_string(), "data": format!("0x{}", hex::encode(data))}, "latest"]),
    );
    r.map(|v| hex::decode(v.as_str().unwrap().trim_start_matches("0x")).unwrap())
        .map_err(|(_, m)| m)
}

// ---------------------------------------------------------------------------
// The source leg: approve, burn, logs.
// ---------------------------------------------------------------------------

#[test]
fn req_sw_16_approve_then_burn_emits_the_v2_logs_in_order() {
    let w = World::new();
    let (token, messenger, minter, transmitter) = {
        let s = w.src.lock().unwrap();
        (
            s.dep.token,
            s.dep.messenger,
            s.dep.minter,
            s.dep.transmitter,
        )
    };
    assert_eq!(
        w.src.lock().unwrap().token_allowance(w.user, messenger),
        U256::ZERO
    );
    let burn = w.burn(3 * ONE_USDC);
    let s = w.src.lock().unwrap();

    // approve is a mined transaction of its own; the allowance went down by the burn.
    assert_eq!(
        s.token_allowance(w.user, messenger),
        U256::MAX - U256::from(3 * ONE_USDC)
    );
    assert_eq!(s.token_balance(w.user), U256::from(97 * ONE_USDC));
    assert_eq!(s.token_balance(minter), U256::ZERO, "the minter burned it");
    assert_eq!(s.token_supply(), U256::from(97 * ONE_USDC));
    assert_eq!(s.nonce_of(w.user), 2);

    assert_eq!(s.tx_success(burn), Some(true));
    let logs = s.tx_logs(burn).unwrap();
    assert_eq!(logs.len(), 5);
    // Transfer(depositor -> minter)
    let t = logs[0].decode::<IErc20::Transfer>().unwrap();
    assert_eq!((logs[0].address, t.from, t.to), (token, w.user, minter));
    assert_eq!(t.value, U256::from(3 * ONE_USDC));
    // Burn, then Transfer(minter -> 0x0)
    assert!(logs[1].decode::<IErc20::Burn>().is_some());
    let t = logs[2].decode::<IErc20::Transfer>().unwrap();
    assert_eq!((t.from, t.to), (minter, Address::ZERO));
    // MessageSent from the transmitter: the V2 message, nonce zero
    assert_eq!(logs[3].address, transmitter);
    let sent = logs[3]
        .decode::<IMessageTransmitterV2::MessageSent>()
        .unwrap();
    let m = MessageV2::decode(&sent.message).unwrap();
    assert_eq!(m.version, MESSAGE_VERSION);
    assert_eq!((m.source_domain, m.destination_domain), (6, 7));
    assert_eq!(m.nonce, B256::ZERO, "the attester assigns the nonce");
    assert_eq!(m.finality_threshold_executed, 0);
    assert_eq!(m.min_finality_threshold, 2000);
    assert_eq!(m.sender, address_to_bytes32(messenger));
    assert_eq!(
        m.recipient,
        address_to_bytes32(w.dst.lock().unwrap().dep.messenger)
    );
    assert_eq!(m.destination_caller, B256::ZERO);
    let b = BurnMessageV2::decode(&m.body).unwrap();
    assert_eq!(b.version, BURN_BODY_VERSION);
    assert_eq!(b.burn_token, address_to_bytes32(token));
    assert_eq!(b.mint_recipient, address_to_bytes32(w.recipient));
    assert_eq!(b.amount, U256::from(3 * ONE_USDC));
    assert_eq!(b.message_sender, address_to_bytes32(w.user));
    assert_eq!(b.fee_executed, U256::ZERO);
    assert_eq!(b.expiration_block, U256::ZERO);
    // DepositForBurn: topics are (sig, burnToken, depositor, minFinalityThreshold)
    assert_eq!(logs[4].address, messenger);
    assert_eq!(logs[4].topics.len(), 4);
    let d = logs[4]
        .decode::<ITokenMessengerV2::DepositForBurn>()
        .unwrap();
    assert_eq!(d.burnToken, token);
    assert_eq!(d.depositor, w.user);
    assert_eq!(d.amount, U256::from(3 * ONE_USDC));
    assert_eq!(d.mintRecipient, address_to_bytes32(w.recipient));
    assert_eq!(d.destinationDomain, 7);
    assert_eq!(d.destinationTokenMessenger, m.recipient);
    assert_eq!(d.destinationCaller, B256::ZERO);
    assert_eq!(d.maxFee, U256::ZERO);
    assert_eq!(d.minFinalityThreshold, 2000);
    assert!(d.hookData.is_empty());
    // The same logs come out of the JSON-RPC receipt with block-level indices.
    drop(s);
    let r = w
        .src
        .lock()
        .unwrap()
        .handle("eth_getTransactionReceipt", &json!([burn.to_string()]))
        .unwrap();
    assert_eq!(r["status"], "0x1");
    assert_eq!(r["logs"].as_array().unwrap().len(), 5);
    assert_eq!(r["logs"][4]["logIndex"], "0x4");
}

#[test]
fn req_sw_16_a_burn_without_an_allowance_reverts_and_moves_nothing() {
    let w = World::new();
    let (token, messenger) = {
        let s = w.src.lock().unwrap();
        (s.dep.token, s.dep.messenger)
    };
    let hash = {
        let mut s = w.src.lock().unwrap();
        let h = s.inject(
            w.user,
            messenger,
            ITokenMessengerV2::depositForBurnCall {
                amount: U256::from(ONE_USDC),
                destinationDomain: DEST_DOMAIN,
                mintRecipient: address_to_bytes32(w.recipient),
                burnToken: token,
                destinationCaller: B256::ZERO,
                maxFee: U256::ZERO,
                minFinalityThreshold: 2000,
            }
            .abi_encode(),
        );
        s.mine();
        h
    };
    let s = w.src.lock().unwrap();
    assert_eq!(s.tx_success(hash), Some(false));
    assert!(s.tx_revert_reason(hash).unwrap().contains("allowance"));
    assert!(s.tx_logs(hash).unwrap().is_empty());
    assert_eq!(s.token_balance(w.user), U256::from(100 * ONE_USDC));
    assert_eq!(
        s.nonce_of(w.user),
        1,
        "a reverted transaction still uses its nonce"
    );
    let r = s.receipt_json(hash);
    assert_eq!(r["status"], "0x0");
}

#[test]
fn req_sw_16_a_burn_can_be_made_to_revert_and_the_checks_of_v2_hold() {
    let w = World::new();
    w.src.lock().unwrap().burn_reverts = true;
    let burn = w.burn(ONE_USDC);
    assert_eq!(w.src.lock().unwrap().tx_success(burn), Some(false));
    w.src.lock().unwrap().burn_reverts = false;

    // A maximum fee at or above the amount, an unsupported token, an over-limit amount.
    let (token, messenger) = {
        let s = w.src.lock().unwrap();
        (s.dep.token, s.dep.messenger)
    };
    let call = |amount: u128, max_fee: u128, token: Address| {
        ITokenMessengerV2::depositForBurnCall {
            amount: U256::from(amount),
            destinationDomain: DEST_DOMAIN,
            mintRecipient: address_to_bytes32(w.recipient),
            burnToken: token,
            destinationCaller: B256::ZERO,
            maxFee: U256::from(max_fee),
            minFinalityThreshold: 2000,
        }
        .abi_encode()
    };
    let tried = |data: Vec<u8>| {
        let mut s = w.src.lock().unwrap();
        let h = s.inject(w.user, messenger, data);
        s.mine();
        (s.tx_success(h).unwrap(), s.tx_revert_reason(h))
    };
    assert_eq!(
        tried(call(5, 5, token)).1.unwrap(),
        "Max fee must be less than amount"
    );
    assert_eq!(
        tried(call(5, 0, Address::repeat_byte(1))).1.unwrap(),
        "Burn token not supported"
    );
    w.src
        .lock()
        .unwrap()
        .set_burn_limit(token, U256::from(2 * ONE_USDC));
    assert_eq!(
        tried(call(3 * ONE_USDC, 0, token)).1.unwrap(),
        "Burn amount exceeds per tx limit"
    );
    assert!(tried(call(ONE_USDC, 0, token)).0, "within the limit");
}

#[test]
fn req_sw_16_signed_transactions_follow_the_nonce_rules() {
    let w = World::new();
    let wallet = crate::wallet::Wallet::new(crate::test_support::TEST_MNEMONIC.to_string());
    let signer = wallet.get_signer(0).unwrap();
    let from = signer.address();
    let (token, messenger, chain_id) = {
        let mut s = w.src.lock().unwrap();
        s.fund_token(from, 5 * ONE_USDC);
        (s.dep.token, s.dep.messenger, s.chain_id)
    };
    let approve = IErc20::approveCall {
        spender: messenger,
        value: U256::MAX,
    }
    .abi_encode();
    let raw0 = sign_call(&signer, chain_id, 0, token, approve.clone(), (10, 10));
    let mut s = w.src.lock().unwrap();
    let h = s.send_raw(&raw0).unwrap();
    assert_eq!(s.send_raw(&raw0).unwrap_err().1, "already known");
    // A replacement needs both fees up 10%.
    let low = sign_call(&signer, chain_id, 0, token, approve.clone(), (10, 10));
    assert_eq!(low.len(), raw0.len());
    let same_fee = sign_call(&signer, chain_id, 0, token, approve.clone(), (10, 11));
    assert!(s.send_raw(&same_fee).unwrap_err().1.contains("underpriced"));
    let bumped = sign_call(&signer, chain_id, 0, token, approve, (11, 11));
    let h2 = s.send_raw(&bumped).unwrap();
    assert_ne!(h, h2);
    s.mine();
    assert!(s.is_mined(h2.parse().unwrap()) && !s.is_mined(h.parse().unwrap()));
    assert_eq!(s.nonce_of(from), 1);
    assert_eq!(
        s.send_raw(&raw0).unwrap_err().1,
        "nonce too low",
        "the old bytes are stale now"
    );
    // The pending count counts what is held.
    let burn = sign_call(
        &signer,
        chain_id,
        1,
        messenger,
        ITokenMessengerV2::depositForBurnCall {
            amount: U256::from(ONE_USDC),
            destinationDomain: DEST_DOMAIN,
            mintRecipient: address_to_bytes32(w.recipient),
            burnToken: token,
            destinationCaller: B256::ZERO,
            maxFee: U256::ZERO,
            minFinalityThreshold: 2000,
        }
        .abi_encode(),
        (10, 10),
    );
    let bh: B256 = s.send_raw(&burn).unwrap().parse().unwrap();
    assert_eq!(
        s.handle(
            "eth_getTransactionCount",
            &json!([from.to_string(), "pending"])
        )
        .unwrap(),
        json!("0x2")
    );
    assert_eq!(
        s.handle(
            "eth_getTransactionCount",
            &json!([from.to_string(), "latest"])
        )
        .unwrap(),
        json!("0x1")
    );
    s.mine();
    assert_eq!(s.tx_success(bh), Some(true));
}

// ---------------------------------------------------------------------------
// The destination leg: attest, relay, mint.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn req_sw_18_attest_then_relay_mints_and_marks_the_nonce_used() {
    let w = World::new();
    let burn = w.burn(3 * ONE_USDC);
    let (msg, att, nonce, exp) = w.attest(burn).await;
    assert_eq!(exp, 0, "no expiry unless the stub is told to set one");
    assert_ne!(nonce, B256::ZERO);
    let m = MessageV2::decode(&msg).unwrap();
    assert_eq!(m.nonce, nonce);
    assert_eq!(m.finality_threshold_executed, 2000);

    let (token, transmitter, messenger) = {
        let d = w.dst.lock().unwrap();
        (d.dep.token, d.dep.transmitter, d.dep.messenger)
    };
    let used = |n: B256| {
        U256::abi_decode(
            &eth_call(
                &w.dst,
                transmitter,
                IMessageTransmitterV2::usedNoncesCall { nonce: n }.abi_encode(),
            )
            .unwrap(),
            true,
        )
        .unwrap()
    };
    assert_eq!(used(nonce), U256::ZERO);
    // The relay is simulated first: eth_call and eth_estimateGas agree.
    assert!(w
        .dst
        .lock()
        .unwrap()
        .handle(
            "eth_estimateGas",
            &json!([{"from": w.relayer.to_string(), "to": transmitter.to_string(),
                     "data": format!("0x{}", hex::encode(World::relay_call(&msg, &att)))}])
        )
        .is_ok());

    let relay = w.relay(w.relayer, &msg, &att);
    assert!(w.dst_ok(relay));
    assert_eq!(used(nonce), U256::from(1u8));
    assert_eq!(used(B256::repeat_byte(9)), U256::ZERO);
    let d = w.dst.lock().unwrap();
    assert_eq!(d.token_balance(w.recipient), U256::from(3 * ONE_USDC));
    assert_eq!(d.mint_tx(nonce), Some(relay));

    let logs = d.tx_logs(relay).unwrap();
    assert_eq!(
        logs.len(),
        4,
        "Mint, Transfer, MintAndWithdraw, MessageReceived"
    );
    assert!(logs[0].decode::<IErc20::Mint>().is_some());
    let t = logs[1].decode::<IErc20::Transfer>().unwrap();
    assert_eq!(
        (logs[1].address, t.from, t.to, t.value),
        (token, Address::ZERO, w.recipient, U256::from(3 * ONE_USDC))
    );
    let mw = logs[2]
        .decode::<ITokenMessengerV2::MintAndWithdraw>()
        .unwrap();
    assert_eq!((logs[2].address, mw.mintToken), (messenger, token));
    // MessageReceived is last, from the transmitter; nonce and threshold are indexed.
    assert_eq!(logs[3].address, transmitter);
    assert_eq!(logs[3].topics.len(), 4);
    let r = logs[3]
        .decode::<IMessageTransmitterV2::MessageReceived>()
        .unwrap();
    assert_eq!(r.caller, w.relayer);
    assert_eq!(r.sourceDomain, SOURCE_DOMAIN);
    assert_eq!(r.nonce, nonce);
    assert_eq!(r.sender, m.sender);
    assert_eq!(r.finalityThresholdExecuted, 2000);
    assert_eq!(r.messageBody, m.body);
}

#[tokio::test]
async fn req_sw_18_a_second_relay_of_the_same_nonce_reverts() {
    let w = World::new();
    let burn = w.burn(ONE_USDC);
    let (msg, att, nonce, _) = w.attest(burn).await;
    assert!(w.dst_ok(w.relay(w.other, &msg, &att)));
    // Simulated: the node refuses it before anything is signed.
    let transmitter = w.dst.lock().unwrap().dep.transmitter;
    let sim = eth_call(&w.dst, transmitter, World::relay_call(&msg, &att));
    assert!(sim.unwrap_err().contains("Nonce already used"));
    // Mined anyway (a rebroadcast of a lost race): it reverts and moves nothing.
    let second = w.relay(w.relayer, &msg, &att);
    assert!(!w.dst_ok(second));
    assert_eq!(w.dst_reason(second), "Nonce already used");
    assert_eq!(
        w.dst.lock().unwrap().token_balance(w.recipient),
        U256::from(ONE_USDC),
        "minted once"
    );
    assert!(w.dst.lock().unwrap().mint_tx(nonce).is_some());
}

#[tokio::test]
async fn req_sw_18_a_bad_attestation_or_an_unattested_message_is_refused() {
    let w = World::new();
    let burn = w.burn(ONE_USDC);
    let (msg, att, _, _) = w.attest(burn).await;
    let bad = w.relay(w.relayer, &msg, &Bytes::from_static(&[1, 2, 3]));
    assert_eq!(w.dst_reason(bad), "Invalid attestation");
    // The source chain's own message (zero nonce) can never be relayed.
    let raw = w.src.lock().unwrap().messages_sent(burn).remove(0);
    let raw = Bytes::from(raw);
    let r = w.relay(w.relayer, &raw, &fake_attestation(&raw));
    assert_eq!(w.dst_reason(r), "Nonce already used");
    // A message for another destination domain.
    let mut m = MessageV2::decode(&msg).unwrap();
    m.destination_domain = 99;
    let bytes = Bytes::from(m.encode());
    let r = w.relay(w.relayer, &bytes, &fake_attestation(&bytes));
    assert_eq!(w.dst_reason(r), "Invalid destination domain");
    // A destination caller other than the relayer.
    let mut m = MessageV2::decode(&msg).unwrap();
    m.destination_caller = address_to_bytes32(w.other);
    let bytes = Bytes::from(m.encode());
    let r = w.relay(w.relayer, &bytes, &fake_attestation(&bytes));
    assert_eq!(w.dst_reason(r), "Invalid caller for message");
    // The real one still works.
    assert!(w.dst_ok(w.relay(w.relayer, &msg, &att)));
}

#[tokio::test]
async fn req_sw_18_a_message_past_its_expiration_block_reverts_until_reattested() {
    let w = World::new();
    w.iris.set_expiry_blocks(5);
    let head = w.dst.lock().unwrap().head();
    let burn = w.burn(2 * ONE_USDC);
    let (msg, att, nonce, exp) = w.attest(burn).await;
    assert_eq!(exp, head + 5);
    let body = BurnMessageV2::decode(&MessageV2::decode(&msg).unwrap().body).unwrap();
    assert_eq!(
        body.expiration_block,
        U256::from(exp),
        "it sits in the burn body"
    );

    w.dst.lock().unwrap().advance(5);
    let late = w.relay(w.relayer, &msg, &att);
    assert!(!w.dst_ok(late));
    assert_eq!(w.dst_reason(late), "Message expired and must be re-signed");

    // Re-attest: the same nonce, a new expiry, a new attestation.
    let r = w.iris.reattest(nonce).await.unwrap();
    assert!(r.is_for(nonce));
    // Asynchronous: the request is only confirmed; nothing changes until the next GET.
    assert_eq!(w.iris.attested(burn, 0).unwrap().0, msg);
    let (msg2, att2, nonce2, exp2) = w.attest(burn).await;
    assert_eq!(nonce2, nonce);
    assert!(exp2 > exp);
    assert_ne!(att2, att);
    assert_ne!(msg2, msg);
    assert!(
        w.dst_ok(w.relay(w.relayer, &msg2, &att2)),
        "the new message passes"
    );
    assert!(w
        .iris
        .requests()
        .iter()
        .any(|r| r.starts_with("POST /v2/reattest/")));
    // After the mint a re-attestation is refused; and so is an unknown nonce.
    assert!(matches!(
        w.iris.reattest(nonce).await.unwrap_err(),
        AttestationError::Status(400, _)
    ));
    assert!(matches!(
        w.iris.reattest(B256::repeat_byte(5)).await.unwrap_err(),
        AttestationError::Status(400, _) | AttestationError::Status(404, _)
    ));
}

#[tokio::test]
async fn req_sw_18_reattestation_can_be_switched_off() {
    let w = World::new();
    w.iris.set_expiry_blocks(5);
    let burn = w.burn(ONE_USDC);
    let (_, _, nonce, _) = w.attest(burn).await;
    w.iris.set_reattest_supported(false);
    assert!(matches!(
        w.iris.reattest(nonce).await.unwrap_err(),
        AttestationError::Status(400, _)
    ));
}

#[tokio::test]
async fn req_sw_18_a_batch_relayed_by_another_gives_one_message_received_per_message() {
    let w = World::new();
    let b1 = w.burn(ONE_USDC);
    let b2 = w.burn(2 * ONE_USDC);
    let b3 = w.burn(4 * ONE_USDC);
    let (m1, a1, n1, _) = w.attest(b1).await;
    let (m2, a2, n2, _) = w.attest(b2).await;
    let (m3, a3, n3, _) = w.attest(b3).await;
    let (batch, transmitter, token) = {
        let d = w.dst.lock().unwrap();
        (d.dep.batch_relayer, d.dep.transmitter, d.dep.token)
    };
    let tx = {
        let mut d = w.dst.lock().unwrap();
        // Another party relays 1 and 3 in one transaction, and 2 is left for us.
        let h = d.inject(
            w.other,
            batch,
            IBatchRelayer::relayAllCall {
                messages: vec![m1.clone(), m3.clone()],
                attestations: vec![a1.clone(), a3.clone()],
            }
            .abi_encode(),
        );
        d.mine();
        h
    };
    assert!(w.dst_ok(tx));
    let d = w.dst.lock().unwrap();
    let logs = d.tx_logs(tx).unwrap();
    let received: Vec<usize> = logs
        .iter()
        .enumerate()
        .filter(|(_, l)| l.address == transmitter && l.decode::<IMessageReceived>().is_some())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(received.len(), 2);
    assert_eq!(logs.len(), 8);
    // Each message's Transfer sits between the previous MessageReceived and its own.
    assert_eq!(received, vec![3, 7]);
    let amount = |i: usize| logs[i].decode::<IErc20::Transfer>().unwrap().value;
    assert_eq!(logs[1].address, token);
    assert_eq!(amount(1), U256::from(ONE_USDC));
    assert_eq!(amount(5), U256::from(4 * ONE_USDC));
    let nonce_at = |i: usize| logs[i].decode::<IMessageReceived>().unwrap().nonce;
    assert_eq!((nonce_at(3), nonce_at(7)), (n1, n3));
    assert_eq!(
        logs[3].decode::<IMessageReceived>().unwrap().caller,
        batch,
        "the batch contract is the caller"
    );
    assert!(d.used_nonce(n1) && d.used_nonce(n3) && !d.used_nonce(n2));
    drop(d);

    // Our relay of 1 now loses; of 2 wins.
    let lost = w.relay(w.relayer, &m1, &a1);
    assert_eq!(w.dst_reason(lost), "Nonce already used");
    assert!(w.dst_ok(w.relay(w.relayer, &m2, &a2)));
    // A batch is all or nothing: one used nonce reverts the lot.
    let mut d = w.dst.lock().unwrap();
    let again = d.inject(
        w.other,
        batch,
        IBatchRelayer::relayAllCall {
            messages: vec![m2.clone()],
            attestations: vec![a2.clone()],
        }
        .abi_encode(),
    );
    d.mine();
    assert_eq!(d.tx_success(again), Some(false));
    assert_eq!(d.token_balance(w.recipient), U256::from(7 * ONE_USDC));
    assert!(d.mint_tx(n2).is_some());
}

type IMessageReceived = IMessageTransmitterV2::MessageReceived;

#[tokio::test]
async fn req_sw_18_one_message_can_always_revert_without_blocking_the_others() {
    let w = World::new();
    let b1 = w.burn(ONE_USDC);
    let b2 = w.burn(ONE_USDC);
    let (m1, a1, n1, _) = w.attest(b1).await;
    let (m2, a2, _, _) = w.attest(b2).await;
    w.dst.lock().unwrap().receive_reverts_nonces.insert(n1);
    let t1 = w.relay(w.relayer, &m1, &a1);
    assert!(!w.dst_ok(t1));
    assert!(w.dst_ok(w.relay(w.relayer, &m2, &a2)));
    assert!(!w.dst.lock().unwrap().used_nonce(n1));
    // Simulation refuses it too, and lifting the switch lets it through.
    let t = w.dst.lock().unwrap().dep.transmitter;
    assert!(eth_call(&w.dst, t, World::relay_call(&m1, &a1)).is_err());
    w.dst.lock().unwrap().receive_reverts_nonces.clear();
    assert!(w.dst_ok(w.relay(w.relayer, &m1, &a1)));
    w.dst.lock().unwrap().receive_reverts_all = true;
    let b3 = w.burn(ONE_USDC);
    let (m3, a3, _, _) = w.attest(b3).await;
    assert!(!w.dst_ok(w.relay(w.relayer, &m3, &a3)));
}

#[tokio::test]
async fn req_sw_18_a_fee_executed_splits_the_mint_and_is_bounded_by_max_fee() {
    let w = World::new();
    w.iris.set_fee_executed(U256::from(3u8));
    // maxFee 5 covers a fee of 3.
    let ok = w.burn_with(10, 5, 2000);
    let (m, a, _, _) = w.attest(ok).await;
    let t = w.relay(w.relayer, &m, &a);
    assert!(w.dst_ok(t));
    {
        let d = w.dst.lock().unwrap();
        assert_eq!(d.token_balance(w.recipient), U256::from(7u8));
        assert_eq!(d.token_balance(d.dep.fee_recipient), U256::from(3u8));
        let logs = d.tx_logs(t).unwrap();
        let transfers: Vec<_> = logs
            .iter()
            .filter_map(|l| l.decode::<IErc20::Transfer>())
            .collect();
        assert_eq!(transfers.len(), 2);
        assert_eq!(transfers[0].to, w.recipient);
        assert_eq!(transfers[0].value, U256::from(7u8));
    }
    // maxFee 2 does not.
    let bad = w.burn_with(10, 2, 2000);
    let (m, a, _, _) = w.attest(bad).await;
    let t = w.relay(w.relayer, &m, &a);
    assert_eq!(w.dst_reason(t), "Fee exceeds max fee");
}

// ---------------------------------------------------------------------------
// The attestation API stub.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn req_sw_18_the_stub_answers_each_mode() {
    let w = World::new();
    let burn = w.burn(ONE_USDC);
    let iris = &w.iris;
    // Set before the first attestation: later changes do not touch an attested message.
    iris.set_expiry_blocks(100);

    iris.set_mode(IrisMode::NotFound);
    assert_eq!(
        iris.messages(6, burn).await.unwrap(),
        MessagesAnswer::Pending
    );
    // The body the real API gave for an unindexed transaction (T-005-11).
    assert_eq!(
        iris.http_get_messages(6, burn),
        (
            404,
            r#"{"error":"Message not found for provided parameters"}"#.into()
        )
    );

    iris.set_mode(IrisMode::EmptyList);
    assert_eq!(
        iris.messages(6, burn).await.unwrap(),
        MessagesAnswer::Pending
    );
    assert_eq!(
        iris.http_get_messages(6, burn),
        (200, r#"{"messages":[]}"#.into())
    );

    iris.set_mode(IrisMode::RateLimited);
    assert_eq!(
        iris.messages(6, burn).await.unwrap_err(),
        AttestationError::RateLimited
    );

    iris.set_mode(IrisMode::ServerError);
    assert!(matches!(
        iris.messages(6, burn).await.unwrap_err(),
        AttestationError::Status(500, _)
    ));

    iris.set_delay_reason(Some("insufficient_fee"));
    iris.set_mode(IrisMode::PendingConfirmations);
    let MessagesAnswer::Messages(m) = iris.messages(6, burn).await.unwrap() else {
        panic!("expected a message");
    };
    assert_eq!(m[0].status, AttestationStatus::PendingConfirmations);
    assert_eq!(m[0].complete, None);
    assert_eq!(m[0].delay_reason.as_deref(), Some("insufficient_fee"));

    iris.set_delay_reason(None);
    iris.set_mode(IrisMode::Complete);
    let MessagesAnswer::Messages(m) = iris.messages(6, burn).await.unwrap() else {
        panic!("expected a message");
    };
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].status, AttestationStatus::Complete);
    let c = m[0].complete.as_ref().unwrap();
    assert_ne!(c.nonce, B256::ZERO);
    assert_eq!(m[0].delay_reason, None);
    assert_eq!(m[0].destination_mint_tx_hash, None, "not minted yet");
    assert!(c.expiration_block.unwrap() > 100);
    // Stable across polls: the same nonce, the same attestation.
    let MessagesAnswer::Messages(again) = iris.messages(6, burn).await.unwrap() else {
        panic!();
    };
    assert_eq!(again, m);

    // The requests are recorded, in order, for the client's timing tests.
    assert_eq!(iris.requests().len(), 9);
    assert!(iris.requests()[0].starts_with("GET /v2/messages/6?transactionHash=0x"));
}

#[tokio::test]
async fn req_sw_18_the_stub_reports_the_mint_transaction_once_minted() {
    let w = World::new();
    w.iris.set_report_mint_tx(true);
    let burn = w.burn(ONE_USDC);
    let (m, a, _, _) = w.attest(burn).await;
    let relay = w.relay(w.other, &m, &a);
    let MessagesAnswer::Messages(got) = w.iris.messages(6, burn).await.unwrap() else {
        panic!();
    };
    assert_eq!(got[0].destination_mint_tx_hash, Some(relay));
    // Switched off, it says nothing (the plan's "when it reports one").
    w.iris.set_report_mint_tx(false);
    let MessagesAnswer::Messages(got) = w.iris.messages(6, burn).await.unwrap() else {
        panic!();
    };
    assert_eq!(got[0].destination_mint_tx_hash, None);
}

#[tokio::test]
async fn req_sw_18_the_stub_knows_nothing_of_unmined_or_unknown_burns() {
    let w = World::new();
    let iris = &w.iris;
    assert_eq!(
        iris.messages(6, B256::repeat_byte(1)).await.unwrap(),
        MessagesAnswer::Pending
    );
    // A reverted burn has no message.
    w.src.lock().unwrap().burn_reverts = true;
    let reverted = w.burn(ONE_USDC);
    assert_eq!(
        iris.messages(6, reverted).await.unwrap(),
        MessagesAnswer::Pending
    );
    w.src.lock().unwrap().burn_reverts = false;
    // Another source domain.
    let ok = w.burn(ONE_USDC);
    assert_eq!(iris.messages(7, ok).await.unwrap(), MessagesAnswer::Pending);
    // Per-transaction modes: one burn pending while another is complete.
    let other = w.burn(ONE_USDC);
    iris.set_mode_for(ok, IrisMode::NotFound);
    assert_eq!(iris.messages(6, ok).await.unwrap(), MessagesAnswer::Pending);
    assert!(matches!(
        iris.messages(6, other).await.unwrap(),
        MessagesAnswer::Messages(_)
    ));
}

// ---------------------------------------------------------------------------
// Reorganisations.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn req_sw_16_a_reorg_removes_a_burn_and_a_rebroadcast_mines_it_again() {
    let w = World::new();
    let burn = w.burn(3 * ONE_USDC);
    let (old_block, old_hash) = w.src.lock().unwrap().tx_block(burn).unwrap();
    let (messenger,) = (w.src.lock().unwrap().dep.messenger,);
    w.src.lock().unwrap().reorg(1, ReorgMode::Drop);
    {
        let s = w.src.lock().unwrap();
        assert!(!s.is_mined(burn));
        assert_eq!(s.receipt_json(burn), Value::Null);
        assert_eq!(s.token_balance(w.user), U256::from(100 * ONE_USDC));
        assert_eq!(s.nonce_of(w.user), 1, "only the approve is left");
        assert_eq!(
            s.token_allowance(w.user, messenger),
            U256::MAX,
            "the allowance is back"
        );
        assert_eq!(s.head(), old_block - 1);
    }
    // The attestation API no longer sees the burn.
    assert_eq!(
        w.iris.messages(6, burn).await.unwrap(),
        MessagesAnswer::Pending
    );
    // evmhot rebroadcasts the same signed bytes; here, the same call again.
    let again = w.burn(3 * ONE_USDC);
    assert_eq!(
        again, burn,
        "the same sender, nonce and call: the same hash"
    );
    let (new_block, new_hash) = w.src.lock().unwrap().tx_block(burn).unwrap();
    assert_eq!(new_block, old_block);
    assert_ne!(new_hash, old_hash, "a rebuilt block has a new hash");
    assert_eq!(w.src.lock().unwrap().tx_success(burn), Some(true));
    assert!(matches!(
        w.iris.messages(6, burn).await.unwrap(),
        MessagesAnswer::Messages(_)
    ));
}

#[test]
fn req_sw_16_a_reorg_can_turn_a_reverted_burn_into_a_success() {
    // The burn's outcome depends on chain state, not on a switch: its sender
    // holds nothing in the first ordering, and is funded first in the second.
    let w = World::new();
    let rich = w.user;
    let poor = Address::repeat_byte(0xd2);
    let (token, messenger) = {
        let s = w.src.lock().unwrap();
        (s.dep.token, s.dep.messenger)
    };
    let burn_call = ITokenMessengerV2::depositForBurnCall {
        amount: U256::from(ONE_USDC),
        destinationDomain: DEST_DOMAIN,
        mintRecipient: address_to_bytes32(w.recipient),
        burnToken: token,
        destinationCaller: B256::ZERO,
        maxFee: U256::ZERO,
        minFinalityThreshold: 2000,
    }
    .abi_encode();
    let mut s = w.src.lock().unwrap();
    // `poor` approved the messenger earlier but holds no tokens.
    s.inject(
        poor,
        token,
        IErc20::approveCall {
            spender: messenger,
            value: U256::MAX,
        }
        .abi_encode(),
    );
    s.mine();
    // First ordering: the burn is mined, then the funding.
    let burn = s.inject(poor, messenger, burn_call);
    s.mine();
    let fund = s.inject(
        rich,
        token,
        IErc20::transferCall {
            to: poor,
            value: U256::from(2 * ONE_USDC),
        }
        .abi_encode(),
    );
    s.mine();
    assert_eq!(s.tx_success(burn), Some(false));
    assert!(s.tx_revert_reason(burn).unwrap().contains("balance"));
    assert_eq!(s.receipt_json(burn)["status"], "0x0");
    assert_eq!(s.tx_success(fund), Some(true));
    let (b1, h1) = s.tx_block(burn).unwrap();

    // The competing chain saw the funding first, in the same block as the burn.
    s.reorg(2, ReorgMode::Requeue);
    s.prioritize(fund);
    s.mine();
    let (b2, h2) = s.tx_block(burn).unwrap();
    assert_eq!(b1, b2, "the same height");
    assert_ne!(h1, h2, "a new block");
    assert_eq!(s.tx_success(fund), Some(true));
    assert_eq!(s.tx_success(burn), Some(true), "now it succeeds");
    let r = s.receipt_json(burn);
    assert_eq!(r["status"], "0x1");
    assert_eq!(r["blockHash"], h2.to_string());
    assert_eq!(s.token_balance(poor), U256::from(ONE_USDC));
    assert_eq!(
        s.nonce_of(poor),
        2,
        "approve and burn: one nonce each, once"
    );
}

#[tokio::test]
async fn req_sw_18_a_reorg_removes_a_mint_and_frees_its_nonce() {
    let w = World::new();
    let burn = w.burn(ONE_USDC);
    let (m, a, nonce, _) = w.attest(burn).await;
    let relay = w.relay(w.other, &m, &a);
    assert!(w.dst.lock().unwrap().used_nonce(nonce));
    w.dst.lock().unwrap().reorg(1, ReorgMode::Drop);
    {
        let d = w.dst.lock().unwrap();
        assert!(!d.used_nonce(nonce), "usedNonces reads false again");
        assert_eq!(d.token_balance(w.recipient), U256::ZERO);
        assert_eq!(d.receipt_json(relay), Value::Null);
    }
    let logs = w
        .dst
        .lock()
        .unwrap()
        .handle(
            "eth_getLogs",
            &json!([{"fromBlock": "0x0", "toBlock": "latest"}]),
        )
        .unwrap();
    assert!(
        logs.as_array().unwrap().is_empty(),
        "the mint's logs went with it"
    );
    // The nonce is free, so our relay can win it now.
    assert!(w.dst_ok(w.relay(w.relayer, &m, &a)));
}

// ---------------------------------------------------------------------------
// The JSON-RPC surface, through alloy's own provider.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn req_sw_17_sender_code_is_none_a_7702_designator_or_a_contract() {
    let w = World::new();
    let delegate = Address::repeat_byte(0x77);
    let eoa = Address::repeat_byte(0x01);
    let delegated = Address::repeat_byte(0x02);
    let contract = Address::repeat_byte(0x03);
    {
        let mut s = w.src.lock().unwrap();
        s.set_code(delegated, designator_7702(delegate));
        s.set_code(contract, Bytes::from_static(&[0x60, 0x80, 0x60, 0x40]));
    }
    assert_eq!(designator_7702(delegate).len(), 23);
    assert_eq!(&designator_7702(delegate)[..3], &[0xef, 0x01, 0x00]);
    let server = serve(w.src.clone()).await;
    let p = crate::test_support::http_provider_boxed(&server.uri());
    assert!(p.get_code_at(eoa).await.unwrap().is_empty());
    assert_eq!(
        p.get_code_at(delegated).await.unwrap(),
        designator_7702(delegate)
    );
    assert_eq!(p.get_code_at(contract).await.unwrap().len(), 4);
    assert!(!p.get_code_at(w.src_token()).await.unwrap().is_empty());
}

#[tokio::test]
async fn req_sw_17_two_endpoints_can_disagree_or_fail() {
    let w = World::new();
    let sender = Address::repeat_byte(0x04);
    let a = Arc::new(std::sync::Mutex::new(Endpoint::default()));
    let b = Arc::new(std::sync::Mutex::new(Endpoint::default()));
    let (sa, sb) = (
        serve_endpoint(w.src.clone(), a.clone()).await,
        serve_endpoint(w.src.clone(), b.clone()).await,
    );
    let (pa, pb) = (
        crate::test_support::http_provider_boxed(&sa.uri()),
        crate::test_support::http_provider_boxed(&sb.uri()),
    );
    assert_eq!(
        pa.get_code_at(sender).await.unwrap(),
        pb.get_code_at(sender).await.unwrap()
    );
    // One endpoint says delegated, the other says no code.
    b.lock()
        .unwrap()
        .code
        .insert(sender, designator_7702(Address::repeat_byte(5)));
    assert!(pa.get_code_at(sender).await.unwrap().is_empty());
    assert_eq!(pb.get_code_at(sender).await.unwrap().len(), 23);
    // One endpoint fails in transport terms for that method only.
    a.lock()
        .unwrap()
        .fail
        .insert("eth_getCode".into(), (-32005, "rate limited".into()));
    assert!(pa.get_code_at(sender).await.is_err());
    assert!(pa.get_block_number().await.is_ok());
    a.lock().unwrap().fail_all = Some((-32603, "down".into()));
    assert!(pa.get_block_number().await.is_err());
}

#[tokio::test]
async fn req_sw_16_the_pre_burn_reads_are_served() {
    let w = World::new();
    let (s_tr, s_ms, s_mn, s_tok) = {
        let s = w.src.lock().unwrap();
        (
            s.dep.transmitter,
            s.dep.messenger,
            s.dep.minter,
            s.dep.token,
        )
    };
    let (d_tr, d_mn, d_tok, d_ms) = {
        let d = w.dst.lock().unwrap();
        (
            d.dep.transmitter,
            d.dep.minter,
            d.dep.token,
            d.dep.messenger,
        )
    };
    let call = |c: &SharedCctp, to, data: Vec<u8>| eth_call(c, to, data);
    // Each side's localDomain.
    let dom = |c: &SharedCctp, to| {
        u32::abi_decode(
            &call(
                c,
                to,
                IMessageTransmitterV2::localDomainCall {}.abi_encode(),
            )
            .unwrap(),
            true,
        )
        .unwrap()
    };
    assert_eq!((dom(&w.src, s_tr), dom(&w.dst, d_tr)), (6, 7));
    // The messenger's local minter and transmitter.
    let addr = |b: Vec<u8>| Address::abi_decode(&b, true).unwrap();
    assert_eq!(
        addr(
            call(
                &w.src,
                s_ms,
                ITokenMessengerV2::localMinterCall {}.abi_encode()
            )
            .unwrap()
        ),
        s_mn
    );
    assert_eq!(
        addr(
            call(
                &w.src,
                s_ms,
                ITokenMessengerV2::localMessageTransmitterCall {}.abi_encode()
            )
            .unwrap()
        ),
        s_tr
    );
    // The burn limit, 10,000,000 USDC.
    let limit = U256::abi_decode(
        &call(
            &w.src,
            s_mn,
            ITokenMinterV2::burnLimitsPerMessageCall { token: s_tok }.abi_encode(),
        )
        .unwrap(),
        true,
    )
    .unwrap();
    assert_eq!(limit, U256::from(10_000_000u64 * ONE_USDC as u64));
    // The destination minter's local token for (source domain, source token).
    let local = addr(
        call(
            &w.dst,
            d_mn,
            ITokenMinterV2::getLocalTokenCall {
                remoteDomain: 6,
                remoteToken: address_to_bytes32(s_tok),
            }
            .abi_encode(),
        )
        .unwrap(),
    );
    assert_eq!(local, d_tok);
    let none = addr(
        call(
            &w.dst,
            d_mn,
            ITokenMinterV2::getLocalTokenCall {
                remoteDomain: 6,
                remoteToken: address_to_bytes32(Address::repeat_byte(1)),
            }
            .abi_encode(),
        )
        .unwrap(),
    );
    assert_eq!(none, Address::ZERO);
    // The remote messenger by domain.
    let remote = B256::abi_decode(
        &call(
            &w.src,
            s_ms,
            ITokenMessengerV2::remoteTokenMessengersCall { domain: 7 }.abi_encode(),
        )
        .unwrap(),
        true,
    )
    .unwrap();
    assert_eq!(remote, address_to_bytes32(d_ms));

    // The minimum fee: zero, then a rate, then a messenger without a fee switch.
    let fee = |amount: u64| {
        call(
            &w.src,
            s_ms,
            ITokenMessengerV2::getMinFeeAmountCall {
                amount: U256::from(amount),
            }
            .abi_encode(),
        )
        .map(|b| U256::abi_decode(&b, true).unwrap())
    };
    assert_eq!(fee(1_000_000).unwrap(), U256::ZERO);
    w.src.lock().unwrap().min_fee = U256::from(1_300u64); // 1.3 bps
    assert_eq!(fee(1_000_000).unwrap(), U256::from(130u64));
    assert_eq!(fee(100).unwrap(), U256::from(1u8), "at least 1");
    assert!(fee(1).unwrap_err().contains("Amount too low"));
    // A burn must offer at least the minimum fee.
    let low = w.burn_with(1_000_000, 100, 2000);
    assert_eq!(
        w.src.lock().unwrap().tx_revert_reason(low).as_deref(),
        Some("Insufficient max fee")
    );
    let enough = w.burn_with(1_000_000, 130, 2000);
    assert_eq!(w.src.lock().unwrap().tx_success(enough), Some(true));
    w.src.lock().unwrap().min_fee_reverts = true;
    assert!(fee(1_000_000).unwrap_err().contains("reverted"));
}

#[tokio::test]
async fn req_sw_18_logs_receipts_and_blocks_read_through_alloys_provider() {
    use alloy::rpc::types::Filter;
    let w = World::new();
    let burn = w.burn(ONE_USDC);
    let (m, a, nonce, _) = w.attest(burn).await;
    let relay = w.relay(w.relayer, &m, &a);
    let (transmitter, token, head) = {
        let d = w.dst.lock().unwrap();
        (d.dep.transmitter, d.dep.token, d.head())
    };
    let server = serve(w.dst.clone()).await;
    let p = crate::test_support::http_provider_boxed(&server.uri());
    assert_eq!(p.get_block_number().await.unwrap(), head);
    assert_eq!(p.get_chain_id().await.unwrap(), 137);

    // MessageReceived by nonce (topic 2), as the mint lookup will ask.
    let f = Filter::new()
        .address(transmitter)
        .event_signature(IMessageReceived::SIGNATURE_HASH)
        .topic2(nonce)
        .from_block(0)
        .to_block(head);
    let logs = p.get_logs(&f).await.unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].transaction_hash, Some(relay));
    assert_eq!(logs[0].log_index, Some(3));
    // Another nonce finds nothing.
    let f2 = f.clone().topic2(B256::repeat_byte(3));
    assert!(p.get_logs(&f2).await.unwrap().is_empty());
    // Transfer(0x0 -> recipient) of the token, as the monitor will ask.
    let f3 = Filter::new()
        .address(token)
        .event_signature(IErc20::Transfer::SIGNATURE_HASH)
        .topic1(B256::ZERO)
        .topic2(address_to_bytes32(w.recipient))
        .from_block(head)
        .to_block(head);
    let t = p.get_logs(&f3).await.unwrap();
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].log_index, Some(1));

    let r = p.get_transaction_receipt(relay).await.unwrap().unwrap();
    assert!(r.status());
    assert_eq!(r.block_number, Some(head));
    assert_eq!(r.inner.logs().len(), 4);
    let blk = p
        .get_block_by_number(alloy::eips::BlockNumberOrTag::Number(head), true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blk.header.hash, Some(w.dst.lock().unwrap().head_hash()));
}

// ---------------------------------------------------------------------------
// The API reference's pending answer, reattest and the contracts' strictness.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn req_sw_18_a_pending_answer_has_no_message_no_nonce_and_assigns_none() {
    let w = World::new();
    w.iris.set_mode(IrisMode::PendingConfirmations);
    let burn = w.burn(ONE_USDC);
    // The wire answer is what Circle sends while the attestation is unavailable.
    let (status, body) = w.iris.http_get_messages(SOURCE_DOMAIN, burn);
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["sourceTxHash"], burn.to_string());
    let m = &v["messages"][0];
    assert_eq!(m["message"], "0x");
    assert_eq!(m["attestation"], "PENDING");
    assert_eq!(m["status"], "pending_confirmations");
    assert!(m["decodedMessage"].is_null(), "no nonce, no fee, no expiry");
    // The parser yields nothing a relayer could mistake for a nonce.
    let MessagesAnswer::Messages(got) = w.iris.messages(SOURCE_DOMAIN, burn).await.unwrap() else {
        panic!("a pending message");
    };
    assert_eq!(got[0].complete, None);
    // And nothing was assigned: only completing the attestation does that.
    assert!(w.iris.attested(burn, 0).is_none());
    w.iris.set_mode(IrisMode::Complete);
    let (_, _, nonce, _) = w.attest(burn).await;
    assert_ne!(nonce, B256::ZERO);
    assert!(w.iris.attested(burn, 0).is_some());
    // usedNonces(0) reads used on the destination, which is why a zero must never be taken.
    let transmitter = w.dst.lock().unwrap().dep.transmitter;
    let used0 = eth_call(
        &w.dst,
        transmitter,
        IMessageTransmitterV2::usedNoncesCall { nonce: B256::ZERO }.abi_encode(),
    );
    assert_eq!(
        U256::abi_decode(&used0.unwrap(), true).unwrap(),
        U256::from(1u8),
        "usedNonces[0] is set at initialisation"
    );
}

#[tokio::test]
async fn req_sw_18_the_stub_attests_only_after_its_finality_delay() {
    let w = World::new();
    w.iris.set_finality_delay_blocks(3);
    let burn = w.burn(ONE_USDC);
    let pending = |g: MessagesAnswer| match g {
        MessagesAnswer::Messages(m) => m[0].complete.is_none(),
        MessagesAnswer::Pending => true,
    };
    assert!(pending(w.iris.messages(SOURCE_DOMAIN, burn).await.unwrap()));
    w.src.lock().unwrap().advance(2);
    assert!(pending(w.iris.messages(SOURCE_DOMAIN, burn).await.unwrap()));
    w.src.lock().unwrap().advance(1);
    let (_, _, nonce, _) = w.attest(burn).await;
    assert_ne!(nonce, B256::ZERO);
}

#[tokio::test]
async fn req_sw_18_reattest_of_a_finalized_unexpired_message_is_refused_with_circles_body() {
    let w = World::new();
    w.iris.set_expiry_blocks(100);
    let burn = w.burn(ONE_USDC);
    let (_, _, nonce, exp) = w.attest(burn).await;
    assert!(exp > w.dst.lock().unwrap().head() + 1, "not expired");
    assert_eq!(
        w.iris.http_reattest(nonce),
        (400, r#"{"code":400,"message":"Bad request."}"#.into())
    );
    assert!(matches!(
        w.iris.reattest(nonce).await.unwrap_err(),
        AttestationError::Status(400, _)
    ));
    // An unknown nonce is a 404 in the same shape.
    assert_eq!(
        w.iris.http_reattest(B256::repeat_byte(5)),
        (404, r#"{"code":404,"message":"Not found."}"#.into())
    );
    // Nothing was queued: the message is as it was.
    let (_, _, _, exp2) = w.attest(burn).await;
    assert_eq!(exp, exp2);
}

#[tokio::test]
async fn req_sw_18_reattest_finalizes_a_pre_finality_message_on_the_next_get() {
    let w = World::new();
    let burn = w.burn_with(ONE_USDC, 0, 1000); // a fast, pre-finality burn
    let (msg, att, nonce, _) = w.attest(burn).await;
    assert_eq!(
        MessageV2::decode(&msg).unwrap().finality_threshold_executed,
        1000
    );
    // Circle's example answers with a decimal nonce; the caller compares it.
    w.iris.set_reattest_nonce_decimal(true);
    let (status, body) = w.iris.http_reattest(nonce);
    assert_eq!(status, 200);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v["message"],
        "Re-attestation successfully requested for nonce."
    );
    assert!(v["nonce"]
        .as_str()
        .unwrap()
        .chars()
        .all(|c| c.is_ascii_digit()));
    assert!(w.iris.reattest(nonce).await.unwrap().is_for(nonce));
    // The next GET shows the finalized message with a new attestation.
    let (msg2, att2, nonce2, _) = w.attest(burn).await;
    assert_eq!(nonce2, nonce);
    assert_eq!(
        MessageV2::decode(&msg2)
            .unwrap()
            .finality_threshold_executed,
        2000
    );
    assert_ne!(att2, att);
    // Now finalized and unexpired, a further request is refused.
    assert!(w.iris.reattest(nonce).await.is_err());
    assert!(w.dst_ok(w.relay(w.relayer, &msg2, &att2)));
}

#[tokio::test]
async fn req_sw_18_a_mint_to_the_zero_address_reverts() {
    let w = World::new();
    // A burn whose mint recipient is the zero address would be refused on the
    // source ("Mint recipient must be nonzero"), so build the message by hand
    // on the destination, as a hostile source could not.
    let burn = w.burn(ONE_USDC);
    let (msg, _, _, _) = w.attest(burn).await;
    let mut m = MessageV2::decode(&msg).unwrap();
    let mut b = BurnMessageV2::decode(&m.body).unwrap();
    b.mint_recipient = address_to_bytes32(Address::ZERO);
    m.body = Bytes::from(b.encode());
    let bytes = Bytes::from(m.encode());
    let r = w.relay(w.relayer, &bytes, &fake_attestation(&bytes));
    assert_eq!(w.dst_reason(r), "FiatToken: mint to the zero address");
    assert!(
        !w.dst.lock().unwrap().used_nonce(m.nonce),
        "the nonce is not spent"
    );
}

#[test]
fn req_sw_16_the_min_fee_switch_affects_the_read_and_not_the_burn() {
    let w = World::new();
    w.src.lock().unwrap().min_fee_reverts = true;
    // depositForBurn does not call getMinFeeAmount, so it still works.
    let burn = w.burn(ONE_USDC);
    assert_eq!(w.src.lock().unwrap().tx_success(burn), Some(true));
    let ms = w.src.lock().unwrap().dep.messenger;
    assert!(eth_call(
        &w.src,
        ms,
        ITokenMessengerV2::getMinFeeAmountCall {
            amount: U256::from(ONE_USDC)
        }
        .abi_encode()
    )
    .is_err());
}
