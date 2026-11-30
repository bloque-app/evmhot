//! F-005 T-005-09: the relayer (`REQ-SW-18`, `REQ-KY-5`, `REQ-FC-1`), driven
//! against the fake CCTP chains. The source network's sweeper burns, attests
//! and looks for mints as in production; the destination's own sweeper relays.
//! The relayer reads the destination through an endpoint of its own, so its
//! calls are counted apart from the mint lookup's. The mnemonic is the
//! well-known development one.

use super::*;
use crate::attestation_client::AttestationHub;
use crate::db::RelayIntent;
use crate::sweeper::{relay_destinations, Relayer};
use alloy::consensus::{TxEip1559, TxEnvelope};
use alloy::eips::eip2718::Decodable2718;

const DEST: &str = "polygon";

struct Relaying {
    dest: Sweeper,
    server: MockServer,
    relayer: Address,
}

impl World {
    /// The destination's sweeper with the relayer, on the attesting burner's
    /// clock, its relayer funded for gas.
    async fn relaying(&self, a: &Attesting) -> Relaying {
        self.relaying_with(a, true).await
    }

    async fn relaying_with(&self, a: &Attesting, funded: bool) -> Relaying {
        let server =
            serve_endpoint(self.dst.clone(), Arc::new(Mutex::new(Endpoint::default()))).await;
        let chains = self.chains("\"hold\"");
        assert_eq!(
            relay_destinations(&chains).into_iter().collect::<Vec<_>>(),
            [DEST],
            "only the destination relays"
        );
        let mut polygon = chains.into_iter().nth(1).unwrap();
        assert_eq!(polygon.name, DEST);
        polygon.block_offset_from_head = OFFSET;
        let provider = http_provider_boxed(&server.uri());
        let faucet = Arc::new(
            Faucet::new(
                TEST_MNEMONIC.to_string(),
                provider.clone(),
                &polygon.existential_deposit,
            )
            .unwrap(),
        );
        let relayer = Relayer::from_faucet_mnemonic(TEST_MNEMONIC).unwrap();
        let address = relayer.address();
        if funded {
            self.dst
                .lock()
                .unwrap()
                .fund_native(address, 10u128.pow(18));
        }
        let hub = AttestationHub::with_api(a.spoiler.clone(), a.clock.clone());
        let dest = Sweeper::new(
            polygon,
            test_webhook_deliverer(self.db.clone()),
            self.db.clone(),
            Wallet::new(TEST_MNEMONIC.to_string()),
            provider,
            faucet,
        )
        .with_attestation(hub)
        .with_relayer(relayer);
        Relaying {
            dest,
            server,
            relayer: address,
        }
    }

    fn open_relay(&self) -> Option<RelayIntent> {
        self.db.open_cctp_relay_intent(DEST).unwrap()
    }

    fn relays_of(&self, part_id: i64) -> Vec<RelayIntent> {
        self.db.cctp_relay_intents_for_part(part_id).unwrap()
    }

    /// Another party's relay reaches the block before evmhot's pending one.
    fn relay_first_by_other(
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
        d.prioritize(h);
        d.mine();
        assert_eq!(d.tx_success(h), Some(true), "{:?}", d.tx_revert_reason(h));
        h
    }
}

impl Relaying {
    async fn calls(&self, method: &str) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        for r in self.server.received_requests().await.unwrap_or_default() {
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

    async fn eth_calls_with(&self, selector: [u8; 4]) -> usize {
        let selector = alloy::primitives::hex::encode_prefixed(selector);
        self.calls("eth_call")
            .await
            .iter()
            .filter(|p| {
                let input = p[0]["input"].as_str().or(p[0]["data"].as_str());
                input.is_some_and(|i| i.starts_with(&selector))
            })
            .count()
    }

    /// The relayer's `usedNonces` reads.
    async fn used_reads(&self) -> usize {
        self.eth_calls_with(IMessageTransmitterV2::usedNoncesCall::SELECTOR)
            .await
    }

    /// The relayer's `receiveMessage` simulations.
    async fn simulations(&self) -> usize {
        self.eth_calls_with(IMessageTransmitterV2::receiveMessageCall::SELECTOR)
            .await
    }

    async fn sends(&self) -> usize {
        self.calls("eth_sendRawTransaction").await.len()
    }
}

fn tx_of(intent: &RelayIntent, i: usize) -> B256 {
    B256::from_str(&intent.txs[i].hash).unwrap()
}

fn decoded(raw: &str) -> TxEip1559 {
    let bytes = alloy::primitives::hex::decode(raw).unwrap();
    match TxEnvelope::decode_2718(&mut &bytes[..]).unwrap() {
        TxEnvelope::Eip1559(s) => s.tx().clone(),
        _ => panic!("not EIP-1559"),
    }
}

fn nonce_of(part: &CctpPart) -> B256 {
    B256::from_str(&part.attestation.as_ref().unwrap().nonce).unwrap()
}

/// REQ-SW-18, REQ-SW-13: the relay of an attested part with an unused nonce is
/// recorded, simulated once, signed by the relayer and broadcast; its receipt
/// is acted on only at the destination's detection height; it closes
/// `succeeded` and the mint lookup then finds and records its mint.
#[tokio::test]
async fn req_sw_18_a_relay_that_wins_is_minted_through_the_mint_lookup() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;

    w.pass(&r.dest).await;
    let intent = w.open_relay().expect("a relay intent");
    assert_eq!(intent.part_id, part.id);
    assert_eq!(intent.chain, DEST);
    assert_eq!(intent.relayer, r.relayer.to_string());
    assert_eq!((intent.nonce, intent.txs.len()), (Some(0), 1));
    assert_eq!(r.simulations().await, 1);
    let tx = tx_of(&intent, 0);
    let signed = decoded(&intent.txs[0].raw);
    let call = IMessageTransmitterV2::receiveMessageCall::abi_decode(&signed.input, true).unwrap();
    assert_eq!((call.message, call.attestation), attested_of(&part));
    assert_eq!(
        signed.to,
        alloy::primitives::TxKind::Call(w.dst.lock().unwrap().dep.transmitter)
    );

    // Mined above the detection height: not acted on, not sent again.
    w.dst.lock().unwrap().mine();
    let sends = r.sends().await;
    w.pass(&r.dest).await;
    assert_eq!(w.open_relay().unwrap().id, intent.id);
    assert_eq!(r.sends().await, sends);

    w.bury_dst();
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_none());
    assert_eq!(w.relays_of(part.id)[0].state, "succeeded");
    assert_eq!(
        w.parts(&key)[0].state,
        PartState::Attested,
        "the relayer records no mint"
    );

    w.pass(&a.sweeper).await;
    let transfers = w.mint_transfers(tx);
    assert_minted_by(
        &w,
        &w.parts(&key)[0],
        tx,
        transfers[0].0,
        U256::from(5 * USDC),
    );
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id).len(), 1, "never relayed twice");
    assert_eq!(w.dst.lock().unwrap().nonce_of(r.relayer), 1);
}

/// REQ-SW-18, INV-7: another relayer's transaction reaches the block first;
/// evmhot's reverts, closes `failed` without counting as a revert of the part,
/// and the part is minted by the other's relay.
#[tokio::test]
async fn req_sw_18_a_relay_that_loses_to_another_relayer_closes_failed() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let ours = tx_of(&w.open_relay().unwrap(), 0);

    let other = w.relay_first_by_other(&[attested_of(&part)]);
    assert_eq!(w.dst.lock().unwrap().tx_success(ours), Some(false));
    w.bury_dst();
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_none());
    assert_eq!(w.relays_of(part.id)[0].state, "failed");
    assert_eq!(
        r.dest.relay_reverts(part.id),
        0,
        "a lost race is no revert of the part"
    );

    w.pass(&a.sweeper).await;
    let transfers = w.mint_transfers(other);
    assert_minted_by(
        &w,
        &w.parts(&key)[0],
        other,
        transfers[0].0,
        U256::from(5 * USDC),
    );
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id).len(), 1);
}

/// REQ-SW-18: another party relays two parts in one batch while evmhot's relay
/// of the first waits; evmhot's reverts and closes `failed`, the second part is
/// never relayed (its nonce is used), and each part is minted by the batch
/// with its own coordinate.
#[tokio::test]
async fn req_sw_18_a_relay_that_loses_to_a_batch_relays_nothing_more() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 15 * USDC, 2).await;
    let parts = w.parts(&key);
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let intent = w.open_relay().unwrap();
    assert_eq!(intent.part_id, parts[0].id, "the oldest part first");
    let ours = tx_of(&intent, 0);

    let batch = w.relay_first_by_other(&[attested_of(&parts[0]), attested_of(&parts[1])]);
    assert_eq!(w.dst.lock().unwrap().tx_success(ours), Some(false));
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(parts[0].id)[0].state, "failed");
    assert!(w.open_relay().is_none());
    assert!(
        w.relays_of(parts[1].id).is_empty(),
        "a used nonce is not relayed"
    );
    assert_eq!(r.dest.relay_reverts(parts[0].id), 0);

    w.pass(&a.sweeper).await;
    let transfers = w.mint_transfers(batch);
    assert_eq!(transfers.len(), 2);
    let after = w.parts(&key);
    assert_minted_by(&w, &after[0], batch, transfers[0].0, transfers[0].1);
    assert_minted_by(&w, &after[1], batch, transfers[1].0, transfers[1].1);
}

/// REQ-SW-18, INV-7: evmhot's relay drops out of the mempool and someone else
/// relays the part. Before resending, `usedNonces` is read: the relay is sent
/// again as it was (so the relayer's nonce is consumed), never re-signed, and
/// left to be mined and revert, which counts as no revert of the part.
#[tokio::test]
async fn req_sw_18_a_lost_relay_whose_nonce_another_used_is_left_to_revert() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let ours = tx_of(&w.open_relay().unwrap(), 0);
    assert!(w.dst.lock().unwrap().evict(ours));
    w.relay_by_other(&[attested_of(&part)]);
    w.bury_dst();

    let reads = r.used_reads().await;
    w.pass(&r.dest).await;
    assert!(
        r.used_reads().await > reads,
        "usedNonces is read before the resend"
    );
    let intent = w.open_relay().expect("left open");
    assert_eq!(
        intent.txs.len(),
        1,
        "never re-signed once the nonce is used"
    );
    assert!(
        w.dst.lock().unwrap().is_pending(ours),
        "sent again as it was"
    );
    assert_eq!(r.simulations().await, 1);

    w.dst.lock().unwrap().mine();
    assert_eq!(w.dst.lock().unwrap().tx_success(ours), Some(false));
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "failed");
    assert_eq!(r.dest.relay_reverts(part.id), 0);
    assert_eq!(w.dst.lock().unwrap().nonce_of(r.relayer), 1);
}

/// REQ-SW-13, REQ-SW-18: a relay dropped from the mempool is sent again, the
/// same signed bytes at the same nonce, after `usedNonces` is read; mined, it
/// wins and the part is minted.
#[tokio::test]
async fn req_sw_18_a_dropped_relay_is_resent_at_the_same_nonce() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let ours = tx_of(&w.open_relay().unwrap(), 0);
    assert!(w.dst.lock().unwrap().evict(ours));

    let reads = r.used_reads().await;
    w.pass(&r.dest).await;
    assert!(r.used_reads().await > reads);
    let intent = w.open_relay().unwrap();
    assert_eq!((intent.nonce, intent.txs.len()), (Some(0), 1));
    assert!(w.dst.lock().unwrap().is_pending(ours));

    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "succeeded");
    w.pass(&a.sweeper).await;
    let transfers = w.mint_transfers(ours);
    assert_minted_by(
        &w,
        &w.parts(&key)[0],
        ours,
        transfers[0].0,
        U256::from(5 * USDC),
    );
}

/// REQ-SW-18: `usedNonces` is read before every resend, and only the first
/// signature is simulated.
#[tokio::test]
async fn req_sw_18_used_nonces_is_read_before_every_resend_and_only_the_first_signature_is_simulated(
) {
    let w = World::new().await;
    let a = w.attesting();
    w.attested_parts(&a, 5 * USDC, 1).await;
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    assert_eq!(r.simulations().await, 1);
    for n in 1..=3 {
        let (reads, sends) = (r.used_reads().await, r.sends().await);
        w.pass(&r.dest).await;
        assert_eq!(r.used_reads().await, reads + 1, "resend {n}");
        assert_eq!(r.sends().await, sends + 1, "resend {n}");
    }
    assert_eq!(r.simulations().await, 1);
    assert_eq!(w.open_relay().unwrap().txs.len(), 1);
}

/// REQ-SW-18: the message expires before the relay is mined; the source's
/// sweeper re-attests it, and the relay is re-signed at the same nonce with
/// the new message and both fee fields raised by at least 10%; it then wins.
#[tokio::test]
async fn req_sw_18_an_expired_message_is_re_attested_and_re_signed_at_the_same_nonce() {
    let w = World::new().await;
    let a = w.attesting();
    a.iris.set_expiry_blocks(500);
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let old = part.attestation.clone().unwrap();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let first = w.open_relay().unwrap();
    let tx0 = tx_of(&first, 0);
    // Lost, and the message expires meanwhile.
    assert!(w.dst.lock().unwrap().evict(tx0));
    let head = w.dst.lock().unwrap().head();
    w.dst.lock().unwrap().advance(old.expiration_block - head);

    // The source's sweeper asks for a re-attestation, then reads it.
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    let renewed = w.parts(&key)[0].clone();
    assert_eq!(renewed.reattestations, 1);
    let new = renewed.attestation.clone().unwrap();
    assert_eq!(new.nonce, old.nonce);
    assert!(new.expiration_block > w.dst.lock().unwrap().head() + 1);

    w.pass(&r.dest).await;
    let intent = w.open_relay().unwrap();
    assert_eq!(intent.id, first.id, "the same intent");
    assert_eq!((intent.nonce, intent.txs.len()), (Some(0), 2));
    let (a0, a1) = (decoded(&intent.txs[0].raw), decoded(&intent.txs[1].raw));
    assert_eq!(a1.nonce, a0.nonce);
    assert!(a1.max_fee_per_gas * 10 >= a0.max_fee_per_gas * 11);
    assert!(a1.max_priority_fee_per_gas * 10 >= a0.max_priority_fee_per_gas * 11);
    let call = IMessageTransmitterV2::receiveMessageCall::abi_decode(&a1.input, true).unwrap();
    assert_eq!((call.message, call.attestation), attested_of(&renewed));
    assert_eq!(r.simulations().await, 1, "a re-sign is not simulated");

    let tx1 = tx_of(&intent, 1);
    w.dst.lock().unwrap().mine();
    assert_eq!(w.dst.lock().unwrap().tx_success(tx1), Some(true));
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "succeeded");
    w.pass(&a.sweeper).await;
    assert_eq!(
        w.parts(&key)[0].mint.as_ref().unwrap().tx_hash,
        tx1.to_string()
    );
}

/// REQ-SW-18: a mined revert (the nonce still unused) closes the intent
/// `failed`, backs the part off for a minute, and the part is relayed again
/// afterwards at the relayer's next nonce.
#[tokio::test]
async fn req_sw_18_a_reverted_relay_is_backed_off_then_retried() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let tx0 = tx_of(&w.open_relay().unwrap(), 0);
    {
        let mut d = w.dst.lock().unwrap();
        d.receive_reverts_nonces.insert(nonce_of(&part));
        d.mine();
        assert_eq!(d.tx_success(tx0), Some(false));
        d.receive_reverts_nonces.clear();
    }
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "failed");
    assert_eq!(r.dest.relay_reverts(part.id), 1);
    assert!(w.open_relay().is_none(), "backed off");

    a.clock.advance(59);
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_none());
    a.clock.advance(1);
    w.pass(&r.dest).await;
    let retry = w.open_relay().expect("retried after a minute");
    assert_eq!(retry.part_id, part.id);
    assert_eq!(retry.nonce, Some(1));
    let tx1 = tx_of(&retry, 0);
    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    w.pass(&a.sweeper).await;
    assert_eq!(
        w.parts(&key)[0].mint.as_ref().unwrap().tx_hash,
        tx1.to_string()
    );
}

/// REQ-SW-18: a simulated revert signs nothing; the intent is dropped
/// unsigned and the part backed off.
#[tokio::test]
async fn req_sw_18_a_simulated_revert_signs_nothing() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.dst.lock().unwrap().receive_reverts_all = true;
    w.pass(&r.dest).await;
    assert_eq!(r.simulations().await, 1);
    assert_eq!(r.sends().await, 0);
    let relays = w.relays_of(part.id);
    assert_eq!(relays.len(), 1);
    assert_eq!(relays[0].state, "dropped");
    assert!(relays[0].txs.is_empty() && relays[0].nonce.is_none());
    assert_eq!(r.dest.relay_reverts(part.id), 1);
    assert_eq!(w.dst.lock().unwrap().nonce_of(r.relayer), 0);
    assert_eq!(w.parts(&key)[0].state, PartState::Attested);
}

/// REQ-SW-18, REQ-OB-4: a message that always reverts is backed off (1, 2, 4,
/// 8 minutes...) and never starves the others, which relay meanwhile; its
/// fifth revert raises `relay_failing`, then again hourly. It is never signed.
#[tokio::test]
async fn req_sw_18_a_message_that_always_reverts_raises_relay_failing_and_starves_none() {
    let log = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .finish(),
    );
    let alerts = |l: &LogBuf| l.text().matches("kind=relay_failing").count();
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 25 * USDC, 3).await;
    let parts = w.parts(&key);
    let bad = parts[0].clone();
    w.dst
        .lock()
        .unwrap()
        .receive_reverts_nonces
        .insert(nonce_of(&bad));
    let r = w.relaying(&a).await;

    // The oldest part reverts in simulation; the next one is relayed at once.
    w.pass(&r.dest).await;
    assert_eq!(r.dest.relay_reverts(bad.id), 1);
    assert_eq!(w.open_relay().unwrap().part_id, parts[1].id);
    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.open_relay().unwrap().part_id, parts[2].id);
    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_none());
    w.pass(&a.sweeper).await;
    let states: Vec<PartState> = w.parts(&key).iter().map(|p| p.state).collect();
    assert_eq!(
        states,
        [PartState::Attested, PartState::Minted, PartState::Minted]
    );

    // Retried after each backoff; the fifth revert raises the alert.
    for reverts in 2..=5u32 {
        assert_eq!(alerts(&log), 0);
        a.clock
            .advance(crate::sweeper::relay_leg_for_tests::backoff_secs(
                reverts - 1,
            ));
        w.pass(&r.dest).await;
        assert_eq!(r.dest.relay_reverts(bad.id), reverts);
    }
    assert_eq!(alerts(&log), 1);
    let line = log
        .text()
        .lines()
        .find(|l| l.contains("kind=relay_failing"))
        .unwrap()
        .to_string();
    assert!(line.contains("network=polygon"), "{line}");
    assert!(line.contains(&format!("deposit=base:{key}")), "{line}");

    // The sixth, within the hour: no new alert; an hour on, again.
    a.clock
        .advance(crate::sweeper::relay_leg_for_tests::backoff_secs(5));
    w.pass(&r.dest).await;
    assert_eq!(r.dest.relay_reverts(bad.id), 6);
    assert_eq!(alerts(&log), 1);
    a.clock.advance(3600 - 960);
    w.pass(&r.dest).await;
    assert_eq!(alerts(&log), 2);

    assert!(w
        .relays_of(bad.id)
        .iter()
        .all(|i| i.state == "dropped" && i.txs.is_empty()));
    assert_eq!(r.sends().await, 2, "only the two good parts were sent");
    assert_eq!(w.parts(&key)[0].state, PartState::Attested);
}

/// REQ-FC-1, REQ-KY-5: the relayer's gas comes from the destination's faucet
/// through `ensure_gas`; while it is short, nothing is signed, and the relay
/// goes out once it is funded.
#[tokio::test]
async fn req_fc_1_the_faucet_funds_the_relayer_through_ensure_gas() {
    crate::sweeper::FUNDING_SETTLE_MS.store(0, std::sync::atomic::Ordering::Relaxed);
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let faucet = Wallet::new(TEST_MNEMONIC.to_string())
        .derive_address(0)
        .unwrap();
    {
        let mut d = w.dst.lock().unwrap();
        d.fund_native(faucet, 10u128.pow(18));
        d.auto_mine = true;
    }
    let r = w.relaying_with(&a, false).await;

    w.pass(&r.dest).await;
    // The faucet sent the relayer a top-up on the destination...
    assert_eq!(w.dst.lock().unwrap().nonce_of(faucet), 1);
    let balance_reads = r.calls("eth_getBalance").await;
    assert!(balance_reads.iter().any(|p| p[0]
        .as_str()
        .unwrap()
        .eq_ignore_ascii_case(&r.relayer.to_string())));
    // ...and (the fake moves no native coin) the relay waits, unsigned.
    let intent = w.open_relay().expect("recorded");
    assert!(intent.txs.is_empty());
    assert_eq!(r.sends().await, 1, "only the faucet's top-up");

    w.dst.lock().unwrap().fund_native(r.relayer, 10u128.pow(18));
    w.pass(&r.dest).await;
    let intent = w.open_relay().unwrap();
    assert_eq!(intent.txs.len(), 1);
    assert_eq!(intent.part_id, part.id);
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "succeeded");
}

/// REQ-KY-5: a network that no `cctp_burn` target names as its destination
/// gets no relayer, and a sweeper without one reads nothing for relays, even
/// with attested parts in the store.
#[tokio::test]
async fn req_ky_5_a_plain_network_has_no_relayer_and_relays_nothing() {
    let plain = parse_chains_toml(
        r#"
[[chains]]
name = "polygon"
chain_id = 137
rpc_url = "https://polygon.example.invalid"
treasury_address = "0x2222222222222222222222222222222222222222"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0x3333333333333333333333333333333333333333"]
"#,
    )
    .unwrap();
    assert!(relay_destinations(&plain).is_empty());
    let w = World::new().await;
    assert!(
        !relay_destinations(&w.chains("\"hold\"")).contains(CHAIN),
        "the source network does not relay"
    );

    let a = w.attesting();
    w.attested_parts(&a, 5 * USDC, 1).await;
    let server = serve_endpoint(w.dst.clone(), Arc::new(Mutex::new(Endpoint::default()))).await;
    let provider = http_provider_boxed(&server.uri());
    let mut polygon = plain.into_iter().next().unwrap();
    polygon.block_offset_from_head = OFFSET;
    let faucet = Arc::new(
        Faucet::new(
            TEST_MNEMONIC.to_string(),
            provider.clone(),
            &polygon.existential_deposit,
        )
        .unwrap(),
    );
    let dest = Sweeper::new(
        polygon,
        test_webhook_deliverer(w.db.clone()),
        w.db.clone(),
        Wallet::new(TEST_MNEMONIC.to_string()),
        provider,
        faucet,
    );
    for _ in 0..3 {
        w.pass(&dest).await;
    }
    let r = Relaying {
        dest,
        server,
        relayer: Address::ZERO,
    };
    assert!(r.calls("eth_call").await.is_empty());
    assert!(r.calls("eth_sendRawTransaction").await.is_empty());
    assert!(w.open_relay().is_none());
}

/// REQ-KY-3, INV-4: through a relay, a resend and a win, the logs (at every
/// level) carry the relayer's address but never the mnemonic or the key.
#[tokio::test]
async fn req_ky_3_the_relayer_key_is_never_logged() {
    let log = LogBuf::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish(),
    );
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    w.pass(&r.dest).await; // a resend
    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    w.pass(&a.sweeper).await;
    assert_eq!(w.parts(&key)[0].state, PartState::Minted);

    let text = log.text().to_lowercase();
    assert!(
        text.contains(&r.relayer.to_string().to_lowercase()),
        "the address is logged"
    );
    assert!(!text.contains(&TEST_MNEMONIC.to_lowercase()));
    let secret = Wallet::new(TEST_MNEMONIC.to_string())
        .get_signer(crate::sweeper::relay_leg_for_tests::RELAYER_INDEX)
        .unwrap()
        .to_bytes();
    let hex = alloy::primitives::hex::encode(secret);
    assert!(!text.contains(&hex), "the relayer key must never be logged");
    // Nor stored: the relay intent holds the address and signed bytes only.
    let stored = format!("{:?}", w.relays_of(w.parts(&key)[0].id));
    assert!(!stored.to_lowercase().contains(&hex));
}
