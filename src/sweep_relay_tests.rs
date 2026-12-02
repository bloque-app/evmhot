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
    /// What the relayer's own endpoint answers differently from the chain.
    ep: SharedEndpoint,
    relayer: Address,
}

impl World {
    /// The destination's sweeper with the relayer, on the attesting burner's
    /// clock, its relayer funded for gas.
    async fn relaying(&self, a: &Attesting) -> Relaying {
        self.relaying_with(a, true).await
    }

    async fn relaying_with(&self, a: &Attesting, funded: bool) -> Relaying {
        let ep: SharedEndpoint = Arc::new(Mutex::new(Endpoint::default()));
        let server = serve_endpoint(self.dst.clone(), ep.clone()).await;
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
            ep,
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
        ep: Arc::new(Mutex::new(Endpoint::default())),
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

// ------------------------------------------------ PR #34 review: part failures

impl World {
    /// Replaces an attested part's stored attestation (as a re-attestation
    /// would), changed by `f`: stored data a part's relay cannot use.
    fn spoil_stored(&self, part: &CctpPart, f: impl FnOnce(&mut crate::db::AttestationRecord)) {
        let mut rec = part.attestation.clone().unwrap();
        f(&mut rec);
        assert!(self.db.record_cctp_attestation(part.id, &rec).unwrap());
    }

    fn capture() -> (LogBuf, tracing::subscriber::DefaultGuard) {
        let log = LogBuf::default();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(log.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .finish(),
        );
        (log, guard)
    }
}

fn count(log: &LogBuf, needle: &str) -> usize {
    log.text().matches(needle).count()
}

/// Two attested parts and the relaying destination; the first part's relay is
/// spoiled by the caller.
async fn two_parts(w: &World, a: &Attesting) -> (String, Vec<CctpPart>) {
    let key = w.attested_parts(a, 15 * USDC, 2).await;
    let parts = w.parts(&key);
    (key, parts)
}

/// PR #34 review 1: a part whose stored message does not decode closes its
/// unsigned intent `dropped`, is backed off, and the next part relays in the
/// same pass.
#[tokio::test]
async fn req_sw_18_a_part_whose_stored_message_is_bad_is_dropped_and_others_relay() {
    let w = World::new().await;
    let a = w.attesting();
    let (_, parts) = two_parts(&w, &a).await;
    w.spoil_stored(&parts[0], |r| r.message = "0xnothex".into());
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let bad = w.relays_of(parts[0].id);
    assert_eq!(bad.len(), 1);
    assert_eq!(bad[0].state, "dropped");
    assert!(bad[0].txs.is_empty());
    assert_eq!(r.dest.relay_reverts(parts[0].id), 1);
    let open = w.open_relay().expect("the next part relays");
    assert_eq!((open.part_id, open.txs.len()), (parts[1].id, 1));
}

/// PR #34 review 1: a part whose stored nonce does not parse is backed off
/// before any intent is recorded, and the next part relays.
#[tokio::test]
async fn req_sw_18_a_part_whose_nonce_is_malformed_is_backed_off_and_others_relay() {
    let w = World::new().await;
    let a = w.attesting();
    let (_, parts) = two_parts(&w, &a).await;
    w.spoil_stored(&parts[0], |r| r.nonce = "0xbad".into());
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    assert!(w.relays_of(parts[0].id).is_empty());
    assert_eq!(r.dest.relay_reverts(parts[0].id), 1);
    assert_eq!(w.open_relay().unwrap().part_id, parts[1].id);
    // Backed off: the next pass does not try it again.
    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_none());
    assert_eq!(r.dest.relay_reverts(parts[0].id), 1);
}

/// PR #34 review 1: a simulation the node answers with an error that is not a
/// revert ("out of gas"), or a gas estimate it refuses ("gas required exceeds
/// allowance"), is the part's own failure: dropped unsigned, backed off, and
/// the next part relays in the same pass.
#[tokio::test]
async fn req_sw_18_a_deterministic_simulation_or_estimate_error_drops_the_part_and_others_relay() {
    for (method, message) in [
        ("eth_call", "out of gas"),
        ("eth_estimateGas", "gas required exceeds allowance (0)"),
    ] {
        let w = World::new().await;
        let a = w.attesting();
        let (_, parts) = two_parts(&w, &a).await;
        w.dst.lock().unwrap().receive_call_errors.insert(
            (method.to_string(), nonce_of(&parts[0])),
            (-32000, message.to_string()),
        );
        let r = w.relaying(&a).await;
        w.pass(&r.dest).await;
        let bad = w.relays_of(parts[0].id);
        assert_eq!(
            (bad.len(), bad[0].state.as_str()),
            (1, "dropped"),
            "{method}"
        );
        assert!(bad[0].txs.is_empty(), "{method}");
        assert_eq!(r.dest.relay_reverts(parts[0].id), 1, "{method}");
        assert_eq!(w.open_relay().unwrap().part_id, parts[1].id, "{method}");
        assert_eq!(r.sends().await, 1, "{method}: only the good part was sent");
    }
}

/// PR #34 review 1: a transport failure of a part's simulation keeps its
/// unsigned intent open and waits; after ten in a row it counts as the part's
/// own: the intent is dropped, the part backed off, and the next part relays.
#[tokio::test]
async fn req_sw_18_transport_failures_wait_then_count_as_the_parts_own() {
    let w = World::new().await;
    let a = w.attesting();
    let (_, parts) = two_parts(&w, &a).await;
    w.dst.lock().unwrap().receive_call_errors.insert(
        ("eth_call".to_string(), nonce_of(&parts[0])),
        (-32603, "internal error".to_string()),
    );
    let r = w.relaying(&a).await;
    let limit = crate::sweeper::relay_leg_for_tests::RELAY_WAIT_LIMIT as usize;
    for n in 1..limit {
        w.pass(&r.dest).await;
        let open = w.open_relay().expect("waiting");
        assert_eq!(open.part_id, parts[0].id, "pass {n}");
        assert!(open.txs.is_empty(), "pass {n}: never signed");
        assert_eq!(r.dest.relay_reverts(parts[0].id), 0, "pass {n}");
    }
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(parts[0].id)[0].state, "dropped");
    assert_eq!(r.dest.relay_reverts(parts[0].id), 1);
    let open = w.open_relay().expect("the next part relays");
    assert_eq!((open.part_id, open.txs.len()), (parts[1].id, 1));
}

/// PR #34 review 1: `usedNonces` reads that fail in transport record nothing
/// and count per part; after ten in a row each part is backed off, then
/// relayed once the reads answer and the backoff is over.
#[tokio::test]
async fn req_sw_18_failing_used_nonces_reads_count_then_back_off() {
    let w = World::new().await;
    let a = w.attesting();
    let (_, parts) = two_parts(&w, &a).await;
    let r = w.relaying(&a).await;
    r.ep.lock()
        .unwrap()
        .fail
        .insert("eth_call".into(), (-32005, "limit exceeded".into()));
    let limit = crate::sweeper::relay_leg_for_tests::RELAY_WAIT_LIMIT;
    for _ in 0..limit {
        w.pass(&r.dest).await;
    }
    for p in &parts {
        assert!(w.relays_of(p.id).is_empty());
        assert_eq!(r.dest.relay_reverts(p.id), 1);
    }
    r.ep.lock().unwrap().fail.clear();
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_none(), "backed off");
    a.clock.advance(60);
    w.pass(&r.dest).await;
    assert_eq!(w.open_relay().unwrap().part_id, parts[0].id);
}

/// PR #34 review 1: a signed intent is never closed for a failure of its part:
/// with its nonce unreadable it stays open and is not resent; once it reads
/// again the relay goes on.
#[tokio::test]
async fn req_sw_18_a_signed_intent_is_never_closed_for_a_part_failure() {
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let intent = w.open_relay().unwrap();
    w.spoil_stored(&part, |rec| rec.nonce = "0xbad".into());
    for _ in 0..12 {
        w.pass(&r.dest).await;
    }
    let still = w.open_relay().expect("still open");
    assert_eq!((still.id, still.txs.len()), (intent.id, 1));
    assert_eq!(still.state, "pending");
    // The stored nonce back: the relay is mined and wins.
    w.spoil_stored(&w.parts(&key)[0], |rec| {
        *rec = part.attestation.clone().unwrap()
    });
    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "succeeded");
}

// ------------------------------------------------- PR #34 review 2: stuck relays

/// REQ-SW-13 for relays: a signed relay unmined with the relayer's nonce free
/// raises `sweep_stuck` once, after the stuck threshold of passes.
#[tokio::test]
async fn req_sw_13_a_stuck_relay_raises_sweep_stuck_once() {
    let (log, _guard) = World::capture();
    let w = World::new().await;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let r = w.relaying(&a).await;
    r.dest.set_stuck_after_passes(3);
    w.pass(&r.dest).await;
    let tx = w.open_relay().unwrap().txs[0].hash.clone();
    for _ in 0..2 {
        w.pass(&r.dest).await;
    }
    assert_eq!(count(&log, "kind=sweep_stuck"), 0);
    w.pass(&r.dest).await;
    assert_eq!(count(&log, "kind=sweep_stuck"), 1);
    let line = log
        .text()
        .lines()
        .find(|l| l.contains("kind=sweep_stuck"))
        .unwrap()
        .to_string();
    assert!(line.contains("network=polygon"), "{line}");
    assert!(line.contains(&format!("deposit=base:{key}")), "{line}");
    assert!(line.contains(&format!("tx={tx}")), "{line}");
    for _ in 0..3 {
        w.pass(&r.dest).await;
    }
    assert_eq!(count(&log, "kind=sweep_stuck"), 1, "once per intent");
}

/// PR #34 review 2: a relay whose priority fee falls below the estimate is
/// repriced after 10 waiting passes, even with its max fee still at the
/// estimate; both fields go up at least 10%.
#[tokio::test]
async fn req_sw_13_a_relay_whose_tip_is_too_low_is_repriced() {
    let w = World::new().await;
    let a = w.attesting();
    w.attested_parts(&a, 5 * USDC, 1).await;
    let r = w.relaying(&a).await;
    r.dest.set_stuck_after_passes(1_000);
    w.pass(&r.dest).await;
    {
        // The estimate's max fee stays 3 gwei (2 x 0.5 + 2); its tip doubles.
        let mut d = w.dst.lock().unwrap();
        d.base_fee = 500_000_000;
        d.priority_fee = 2_000_000_000;
    }
    for _ in 0..9 {
        w.pass(&r.dest).await;
    }
    assert_eq!(w.open_relay().unwrap().txs.len(), 1);
    w.pass(&r.dest).await;
    let intent = w.open_relay().unwrap();
    assert_eq!(intent.txs.len(), 2, "repriced on the tip");
    let (old, new) = (decoded(&intent.txs[0].raw), decoded(&intent.txs[1].raw));
    assert_eq!(
        old.max_fee_per_gas, 3_000_000_000,
        "the max fee was not below"
    );
    assert_eq!(new.nonce, old.nonce);
    assert!(new.max_fee_per_gas * 10 >= old.max_fee_per_gas * 11);
    assert!(new.max_priority_fee_per_gas * 10 >= old.max_priority_fee_per_gas * 11);
    assert!(new.max_priority_fee_per_gas >= 2_000_000_000);
    assert!(w
        .dst
        .lock()
        .unwrap()
        .is_pending(B256::from_str(&intent.txs[1].hash).unwrap()));
}

/// PR #34 review 2: a failing broadcast is warned about at most every 10
/// minutes per intent; "already known" is not warned about at all.
#[tokio::test]
async fn req_sw_18_broadcast_errors_are_warned_about_at_most_every_ten_minutes() {
    let (log, _guard) = World::capture();
    let w = World::new().await;
    let a = w.attesting();
    w.attested_parts(&a, 5 * USDC, 1).await;
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    for _ in 0..3 {
        w.pass(&r.dest).await; // "already known"
    }
    let warned = |l: &LogBuf| {
        l.text()
            .lines()
            .filter(|x| x.contains("WARN") && x.contains("broadcast of relay"))
            .count()
    };
    assert_eq!(warned(&log), 0);
    r.ep.lock().unwrap().fail.insert(
        "eth_sendRawTransaction".into(),
        (-32000, "node refused".into()),
    );
    for _ in 0..3 {
        w.pass(&r.dest).await;
    }
    assert_eq!(warned(&log), 1);
    a.clock.advance(600);
    w.pass(&r.dest).await;
    assert_eq!(warned(&log), 2);
}

// ------------------------------------------------ PR #34 review 3: the revert cap

/// PR #34 review 3: after five mined reverts of relays carrying its current
/// attestation a part is not relayed again, also after a restart (the count is
/// the stored `failed` intents), and `relay_failing` is raised again after the
/// restart; a re-attestation lifts the cap.
#[tokio::test]
async fn req_sw_18_five_mined_reverts_cap_a_part_until_it_is_attested_again() {
    let (log, _guard) = World::capture();
    let w = World::new().await;
    let a = w.attesting();
    a.iris.set_expiry_blocks(1_000);
    a.iris.set_reattest_renews_live(true);
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    let cap = crate::sweeper::relay_leg_for_tests::RELAY_REVERT_CAP;
    for n in 1..=cap {
        w.pass(&r.dest).await;
        let tx = tx_of(&w.open_relay().expect("relayed"), 0);
        {
            let mut d = w.dst.lock().unwrap();
            d.receive_reverts_nonces.insert(nonce_of(&part));
            d.mine();
            d.receive_reverts_nonces.clear();
            assert_eq!(d.tx_success(tx), Some(false));
        }
        w.bury_dst();
        w.pass(&r.dest).await;
        assert_eq!(r.dest.relay_reverts(part.id), n);
        a.clock
            .advance(crate::sweeper::relay_leg_for_tests::backoff_secs(n));
    }
    assert_eq!(count(&log, "kind=relay_failing"), 1);
    let failed = w.relays_of(part.id);
    assert_eq!(failed.len(), cap as usize);
    assert!(failed.iter().all(|i| i.state == "failed"));

    // Capped: never relayed again, the backoff long over.
    a.clock.advance(3 * 3600);
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_none());
    assert_eq!(w.relays_of(part.id).len(), cap as usize);

    // A restart forgets the memory, not the cap; the alert comes back.
    let alerts = count(&log, "kind=relay_failing");
    let r2 = w.relaying(&a).await;
    w.pass(&r2.dest).await;
    assert!(w.open_relay().is_none());
    assert_eq!(count(&log, "kind=relay_failing"), alerts + 1);

    // A re-attestation (a new message for the nonce) lifts it.
    let expiry = part.attestation.as_ref().unwrap().expiration_block;
    let head = w.dst.lock().unwrap().head();
    w.dst.lock().unwrap().advance(expiry - 100 - head);
    w.pass(&a.sweeper).await;
    a.clock.advance(60);
    w.pass(&a.sweeper).await;
    let renewed = w.parts(&key)[0].clone();
    assert_eq!(renewed.reattestations, 1);
    w.pass(&r2.dest).await;
    let open = w.open_relay().expect("relayed again");
    let signed = decoded(&open.txs[0].raw);
    let call = IMessageTransmitterV2::receiveMessageCall::abi_decode(&signed.input, true).unwrap();
    assert_eq!((call.message, call.attestation), attested_of(&renewed));
}

// ---------------------------------------------- PR #34 review 5: pause on review

/// PR #34 review 5, INV-9: the relayer's nonce used by a transaction that is
/// not ours for 64 blocks closes the intent `review`, raises `sweep_review`,
/// and pauses the relayer: the next part is not relayed.
#[tokio::test]
async fn inv_9_a_relayer_nonce_used_by_another_pauses_the_relayer() {
    let (log, _guard) = World::capture();
    let w = World::new().await;
    let a = w.attesting();
    let (key, parts) = two_parts(&w, &a).await;
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let ours = tx_of(&w.open_relay().unwrap(), 0);
    {
        // Another process signs with the relayer's key at its nonce.
        let mut d = w.dst.lock().unwrap();
        assert!(d.evict(ours));
        d.inject(r.relayer, Address::repeat_byte(0x42), vec![]);
        d.mine();
        assert_eq!(d.nonce_of(r.relayer), 1);
    }
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_some(), "receipts may lag: not yet");
    w.dst.lock().unwrap().advance(64);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(parts[0].id)[0].state, "review_gone");
    assert!(r.dest.relay_is_paused());
    assert_eq!(count(&log, "kind=sweep_review"), 1);
    let line = log
        .text()
        .lines()
        .find(|l| l.contains("kind=sweep_review"))
        .unwrap()
        .to_string();
    assert!(line.contains("network=polygon"), "{line}");
    assert!(line.contains(&format!("deposit=base:{key}")), "{line}");
    for _ in 0..3 {
        w.pass(&r.dest).await;
    }
    assert!(w.open_relay().is_none());
    assert!(
        w.relays_of(parts[1].id).is_empty(),
        "paused: nothing more is signed"
    );
    // Hourly while paused.
    a.clock.advance(3600);
    w.pass(&r.dest).await;
    assert_eq!(count(&log, "kind=sweep_review"), 2);
}

// ------------------------------------------------- PR #34 review 6: error paths

/// REQ-KY-3, INV-4 on the error paths: a derivation failure, a signing
/// failure, a simulation the node refuses and a gas estimate it refuses log
/// neither the mnemonic nor the relayer's key.
#[tokio::test]
async fn req_ky_3_the_relayer_key_is_never_logged_on_error_paths() {
    let (log, _guard) = World::capture();
    let phrase = "zebra unicorn notaword";
    let e = Relayer::from_faucet_mnemonic(phrase).err().unwrap();
    tracing::error!("relayer derivation failed: {e:#} ({e:?})");

    let w = World::new().await;
    let a = w.attesting();
    let (_, parts) = two_parts(&w, &a).await;
    {
        let mut d = w.dst.lock().unwrap();
        d.receive_call_errors.insert(
            ("eth_call".into(), nonce_of(&parts[0])),
            (-32000, "out of gas".into()),
        );
        d.receive_call_errors.insert(
            ("eth_estimateGas".into(), nonce_of(&parts[1])),
            (-32000, "gas required exceeds allowance (0)".into()),
        );
    }
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    assert_eq!(r.dest.relay_reverts(parts[0].id), 1);
    assert_eq!(r.dest.relay_reverts(parts[1].id), 1);
    let sign_error = r.dest.relay_sign_failure().await;
    assert!(
        sign_error.contains("failed to sign the relay"),
        "{sign_error}"
    );
    tracing::error!("{sign_error}");

    let text = log.text().to_lowercase();
    assert!(text.contains("simulation") && text.contains("gas estimate"));
    assert!(!text.contains("zebra") && !text.contains("notaword"));
    assert!(!text.contains(&TEST_MNEMONIC.to_lowercase()));
    let secret = Wallet::new(TEST_MNEMONIC.to_string())
        .get_signer(crate::sweeper::relay_leg_for_tests::RELAYER_INDEX)
        .unwrap()
        .to_bytes();
    let hex = alloy::primitives::hex::encode(secret);
    assert!(!text.contains(&hex), "the relayer key must never be logged");
    assert!(!sign_error.to_lowercase().contains(&hex));
}

// ------------------------- REQ-SW-13: the relay's review window in seconds

const TIMESTAMPS: &str = "eth_getBlockByNumber";

/// A relay intent whose nonce another process used, seen once: the window's
/// first block is the head now.
async fn relay_nonce_taken(w: &World) -> (Relaying, Vec<CctpPart>) {
    let a = w.attesting();
    let (_key, parts) = two_parts(w, &a).await;
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    let ours = tx_of(&w.open_relay().unwrap(), 0);
    {
        let mut d = w.dst.lock().unwrap();
        assert!(d.evict(ours));
        d.inject(r.relayer, Address::repeat_byte(0x42), vec![]);
        d.mine();
    }
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_some(), "receipts may lag: not yet");
    (r, parts)
}

#[tokio::test]
async fn req_sw_13_a_fast_destination_is_reviewed_after_128_seconds_not_64_blocks() {
    let w = World::new().await;
    w.dst.lock().unwrap().secs_per_block = 1;
    let (r, parts) = relay_nonce_taken(&w).await;
    w.dst.lock().unwrap().advance(64);
    w.pass(&r.dest).await;
    assert_eq!(
        w.relays_of(parts[0].id)[0].state,
        "pending",
        "64 blocks, 64 s"
    );
    w.dst.lock().unwrap().advance(64);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(parts[0].id)[0].state, "review_gone");
}

#[tokio::test]
async fn req_sw_13_a_relay_window_stays_open_while_timestamps_cannot_be_read() {
    let w = World::new().await;
    let (r, parts) = relay_nonce_taken(&w).await;
    r.ep.lock()
        .unwrap()
        .fail
        .insert(TIMESTAMPS.into(), (-32000, "header not found".into()));
    w.dst.lock().unwrap().advance(200);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(parts[0].id)[0].state, "pending");
    r.ep.lock().unwrap().fail.remove(TIMESTAMPS);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(parts[0].id)[0].state, "review_gone");
}

// ------------- REQ-SW-13: the watch of a relay intent after review (amendment 0009)

/// A relay whose transaction was mined at the relayer's nonce on a chain
/// whose receipt index lags (the relayer's endpoint answers no receipt), so
/// after 64 blocks and 128 s it is sent to review: `review_gone`, watched.
async fn relay_reviewed(w: &World, reverting: bool) -> (Relaying, Attesting, String, CctpPart) {
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    assert!(w.open_relay().is_some());
    r.ep.lock().unwrap().hide_receipts = true;
    {
        let mut d = w.dst.lock().unwrap();
        if reverting {
            d.receive_reverts_nonces.insert(nonce_of(&part));
        }
        d.mine();
        d.receive_reverts_nonces.clear();
    }
    w.bury_dst();
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "pending", "receipts may lag");
    w.dst.lock().unwrap().advance(64);
    w.pass(&r.dest).await;
    let intent = &w.relays_of(part.id)[0];
    assert_eq!(intent.state, "review_gone");
    assert!(intent.gone_block > 0);
    assert!(r.dest.relay_is_paused());
    (r, a, key, part)
}

/// A late successful receipt of ours settles the intent `succeeded`, lifts the
/// pause, and the mint lookup then records the mint (the relayer does not).
#[tokio::test]
async fn req_sw_13_a_late_successful_relay_receipt_in_the_watch_closes_it_succeeded() {
    let (log, _guard) = World::capture();
    let w = World::new().await;
    let (r, a, key, part) = relay_reviewed(&w, false).await;
    assert_eq!(count(&log, "kind=sweep_review"), 1);
    let tx = tx_of(&w.relays_of(part.id)[0], 0);

    // Still no receipt: still watched, still paused.
    for _ in 0..3 {
        w.pass(&r.dest).await;
    }
    assert_eq!(w.relays_of(part.id)[0].state, "review_gone");
    assert!(r.dest.relay_is_paused());

    r.ep.lock().unwrap().hide_receipts = false;
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "succeeded");
    assert!(!r.dest.relay_is_paused(), "the nonce was ours: not paused");
    assert!(log.text().contains("is no longer paused"));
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
}

/// A late reverted receipt closes it `failed`, counted as any mined revert.
#[tokio::test]
async fn req_sw_13_a_late_reverted_relay_receipt_in_the_watch_closes_it_failed_and_counts() {
    let w = World::new().await;
    let (r, _a, _key, part) = relay_reviewed(&w, true).await;
    assert_eq!(r.dest.relay_reverts(part.id), 0);
    r.ep.lock().unwrap().hide_receipts = false;
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "failed");
    assert_eq!(r.dest.relay_reverts(part.id), 1);
    assert!(!r.dest.relay_is_paused());
}

/// With no receipt by the end of the watch (5,000 blocks and 10,000 s), the
/// review is final and the pause stays.
#[tokio::test]
async fn req_sw_13_no_relay_receipt_by_the_end_of_the_watch_makes_the_review_final() {
    let w = World::new().await;
    let (r, _a, _key, part) = relay_reviewed(&w, false).await;
    w.dst.lock().unwrap().advance(4_990);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "review_gone", "not yet");
    w.dst.lock().unwrap().advance(20);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "review");
    assert!(r.dest.relay_is_paused(), "a final review keeps the pause");
    // Final: a receipt that turns up now changes nothing.
    r.ep.lock().unwrap().hide_receipts = false;
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "review");
}

/// A fast chain: 5,000 blocks of 1 s are not 10,000 s.
#[tokio::test]
async fn req_sw_13_a_fast_destination_is_watched_for_10000_seconds_not_5000_blocks() {
    let w = World::new().await;
    w.dst.lock().unwrap().secs_per_block = 1;
    let a = w.attesting();
    let key = w.attested_parts(&a, 5 * USDC, 1).await;
    let part = w.parts(&key)[0].clone();
    let r = w.relaying(&a).await;
    w.pass(&r.dest).await;
    r.ep.lock().unwrap().hide_receipts = true;
    w.dst.lock().unwrap().mine();
    w.bury_dst();
    w.pass(&r.dest).await;
    w.dst.lock().unwrap().advance(128);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "review_gone");
    w.dst.lock().unwrap().advance(5_000);
    w.pass(&r.dest).await;
    assert_eq!(
        w.relays_of(part.id)[0].state,
        "review_gone",
        "5,000 blocks, 5,000 s"
    );
    w.dst.lock().unwrap().advance(5_000);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "review");
}

/// A timestamp that cannot be read keeps the watch open.
#[tokio::test]
async fn req_sw_13_a_relay_watch_stays_open_while_timestamps_cannot_be_read() {
    let w = World::new().await;
    let (r, _a, _key, part) = relay_reviewed(&w, false).await;
    r.ep.lock()
        .unwrap()
        .fail
        .insert(TIMESTAMPS.into(), (-32000, "header not found".into()));
    w.dst.lock().unwrap().advance(5_100);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "review_gone");
    r.ep.lock().unwrap().fail.remove(TIMESTAMPS);
    w.pass(&r.dest).await;
    assert_eq!(w.relays_of(part.id)[0].state, "review");
}

/// A network with no relayer watches nothing, whatever the store holds.
#[tokio::test]
async fn req_sw_13_a_plain_network_does_not_watch_relay_intents() {
    let w = World::new().await;
    let (r, _a, _key, part) = relay_reviewed(&w, false).await;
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
    r.ep.lock().unwrap().hide_receipts = false;
    w.dst.lock().unwrap().advance(6_000);
    for _ in 0..2 {
        w.pass(&dest).await;
    }
    assert_eq!(w.relays_of(part.id)[0].state, "review_gone");
    let reads = Relaying {
        dest,
        server,
        ep: Arc::new(Mutex::new(Endpoint::default())),
        relayer: Address::ZERO,
    }
    .calls("eth_getTransactionReceipt")
    .await;
    assert!(reads.is_empty(), "no receipt is read for a relay");
}
