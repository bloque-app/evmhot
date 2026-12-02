//! The Postgres arm of the `cctp_burn` store (amendment 0008, F-005). Child of
//! [`super`] (the Postgres backend) so it can use its pool.

use super::PostgresBackend;
use crate::db::cctp::{
    AttestationRecord, BurnRecord, CctpParams, CctpPart, CommittedDeposit, DepositRoute,
    MintRecord, NewCctpPart, NewRelayIntent, PartState, RelayIntent, Route, RouteChange, RouteFix,
    SenderVerdict, COMMITTING_PART_STATES, RELAY_FINAL_STATES,
};
use crate::db::IntentTx;
use anyhow::{bail, Result};
use postgres::Row;

const PART_COLUMNS: &str =
    "id, chain, deposit_key, part_index, amount, state, burn_intent_id, dest_head,
    token_messenger, message_transmitter, destination, destination_token, mint_recipient,
    source_domain, destination_domain, attestation_url, min_finality_threshold, max_fee,
    burn_tx_hash, burn_block_number, burn_block_hash, burned_at,
    message, message_hash, nonce, expiration_block, attestation, reattestations,
    mint_tx_hash, mint_block_number, mint_block_hash, mint_log_index, mint_amount,
    burn_message";

const RELAY_COLUMNS: &str =
    "id, chain, part_id, relayer, state, tx_hash, nonce, raw_tx, txs, passes, gone_block";

fn part_from_row(r: &Row) -> Result<CctpPart> {
    let state: String = r.get(5);
    let burn_tx_hash: Option<String> = r.get(18);
    let burn = burn_tx_hash.map(|tx_hash| BurnRecord {
        tx_hash,
        block_number: r.get::<_, i64>(19) as u64,
        block_hash: r.get(20),
        accepted_at: r.get::<_, i64>(21) as u64,
        message: r.get::<_, Option<String>>(33).unwrap_or_default(),
    });
    let message: Option<String> = r.get(22);
    let attestation = message.map(|message| AttestationRecord {
        message,
        message_hash: r.get(23),
        nonce: r.get(24),
        expiration_block: r.get::<_, i64>(25) as u64,
        attestation: r.get(26),
    });
    let mint_tx_hash: Option<String> = r.get(28);
    let mint = mint_tx_hash.map(|tx_hash| MintRecord {
        tx_hash,
        block_number: r.get::<_, i64>(29) as u64,
        block_hash: r.get(30),
        log_index: r.get::<_, i64>(31) as u64,
        amount: r.get(32),
    });
    Ok(CctpPart {
        id: r.get(0),
        chain: r.get(1),
        deposit_key: r.get(2),
        part_index: r.get::<_, i64>(3) as u64,
        amount: r.get(4),
        state: PartState::parse(&state)?,
        burn_intent_id: r.get(6),
        dest_head: r.get::<_, i64>(7) as u64,
        params: CctpParams {
            token_messenger: r.get(8),
            message_transmitter: r.get(9),
            destination: r.get(10),
            destination_token: r.get(11),
            mint_recipient: r.get(12),
            source_domain: r.get::<_, i64>(13) as u32,
            destination_domain: r.get::<_, i64>(14) as u32,
            attestation_url: r.get(15),
            min_finality_threshold: r.get::<_, i64>(16) as u32,
            max_fee: r.get(17),
        },
        burn,
        attestation,
        reattestations: r.get::<_, i64>(27) as u64,
        mint,
    })
}

fn relay_from_row(r: &Row) -> Result<RelayIntent> {
    let txs: String = r.get(8);
    Ok(RelayIntent {
        id: r.get(0),
        chain: r.get(1),
        part_id: r.get(2),
        relayer: r.get(3),
        state: r.get(4),
        tx_hash: r.get(5),
        nonce: r.get::<_, Option<i64>>(6).map(|n| n as u64),
        raw_tx: r.get(7),
        txs: serde_json::from_str(&txs)?,
        passes: r.get::<_, i64>(9) as u64,
        gone_block: r.get::<_, i64>(10) as u64,
    })
}

impl PostgresBackend {
    pub fn get_deposit_route(
        &self,
        chain: &str,
        deposit_key: &str,
    ) -> Result<Option<DepositRoute>> {
        let mut guard = self.conn()?;
        let row = guard.client().query_opt(
            "SELECT route, target_snapshot FROM deposit_routes WHERE chain = $1 AND deposit_key = $2",
            &[&chain, &deposit_key],
        )?;
        row.map(|r| DepositRoute::from_columns(&r.get::<_, String>(0), r.get(1)))
            .transpose()
    }

    pub fn fix_deposit_route(
        &self,
        chain: &str,
        deposit_key: &str,
        token_address: &str,
        wanted: &DepositRoute,
    ) -> Result<RouteFix> {
        let mut guard = self.conn()?;
        let mut tx = guard.client().transaction()?;
        // The row is locked while it is compared, so two planners agree.
        let existing = tx.query_opt(
            "SELECT route, target_snapshot FROM deposit_routes
             WHERE chain = $1 AND deposit_key = $2 FOR UPDATE",
            &[&chain, &deposit_key],
        )?;
        let fix = match existing {
            None => {
                let n = tx.execute(
                    "INSERT INTO deposit_routes (chain, deposit_key, token_address, route, target_snapshot)
                     VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
                    &[
                        &chain,
                        &deposit_key,
                        &token_address,
                        &wanted.route.as_str(),
                        &wanted.target_snapshot,
                    ],
                )?;
                if n != 1 {
                    // Lost a race with another planner: let the caller plan again.
                    bail!("deposit route for {deposit_key} was recorded concurrently; retry");
                }
                RouteFix {
                    effective: wanted.clone(),
                    change: RouteChange::Recorded,
                }
            }
            Some(row) => {
                let old = DepositRoute::from_columns(&row.get::<_, String>(0), row.get(1))?;
                if old == *wanted {
                    RouteFix {
                        effective: old,
                        change: RouteChange::Unchanged,
                    }
                } else if old.route == Route::CctpBurn
                    && !has_committing_part(&mut tx, chain, deposit_key)?
                {
                    tx.execute(
                        "UPDATE deposit_routes SET route = $3, target_snapshot = $4
                         WHERE chain = $1 AND deposit_key = $2",
                        &[
                            &chain,
                            &deposit_key,
                            &wanted.route.as_str(),
                            &wanted.target_snapshot,
                        ],
                    )?;
                    RouteFix {
                        effective: wanted.clone(),
                        change: RouteChange::Replaced { from: old },
                    }
                } else {
                    RouteFix {
                        effective: old,
                        change: RouteChange::Kept,
                    }
                }
            }
        };
        tx.commit()?;
        Ok(fix)
    }

    pub fn get_sender_verdict(
        &self,
        chain: &str,
        deposit_key: &str,
    ) -> Result<Option<SenderVerdict>> {
        let mut guard = self.conn()?;
        let row = guard.client().query_opt(
            "SELECT verdict FROM sender_verdicts WHERE chain = $1 AND deposit_key = $2",
            &[&chain, &deposit_key],
        )?;
        row.map(|r| SenderVerdict::parse(&r.get::<_, String>(0)))
            .transpose()
    }

    pub fn record_sender_verdict(
        &self,
        chain: &str,
        deposit_key: &str,
        verdict: SenderVerdict,
    ) -> Result<SenderVerdict> {
        let mut guard = self.conn()?;
        let mut tx = guard.client().transaction()?;
        tx.execute(
            "INSERT INTO sender_verdicts (chain, deposit_key, verdict) VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
            &[&chain, &deposit_key, &verdict.as_str()],
        )?;
        let row = tx.query_one(
            "SELECT verdict FROM sender_verdicts WHERE chain = $1 AND deposit_key = $2",
            &[&chain, &deposit_key],
        )?;
        tx.commit()?;
        SenderVerdict::parse(&row.get::<_, String>(0))
    }

    pub fn create_cctp_part(&self, new: &NewCctpPart) -> Result<i64> {
        let mut guard = self.conn()?;
        let row = guard.client().query_one(
            "INSERT INTO cctp_parts
             (chain, deposit_key, part_index, amount, state, burn_intent_id, dest_head,
              token_messenger, message_transmitter, destination, destination_token,
              mint_recipient, source_domain, destination_domain, attestation_url,
              min_finality_threshold, max_fee)
             VALUES ($1, $2, $3, $4, 'burning', $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
             RETURNING id",
            &[
                &new.chain,
                &new.deposit_key,
                &(new.part_index as i64),
                &new.amount,
                &new.burn_intent_id,
                &(new.dest_head as i64),
                &new.params.token_messenger,
                &new.params.message_transmitter,
                &new.params.destination,
                &new.params.destination_token,
                &new.params.mint_recipient,
                &(new.params.source_domain as i64),
                &(new.params.destination_domain as i64),
                &new.params.attestation_url,
                &(new.params.min_finality_threshold as i64),
                &new.params.max_fee,
            ],
        )?;
        Ok(row.get(0))
    }

    pub fn get_cctp_part(&self, id: i64) -> Result<Option<CctpPart>> {
        let mut guard = self.conn()?;
        let row = guard.client().query_opt(
            &format!("SELECT {PART_COLUMNS} FROM cctp_parts WHERE id = $1"),
            &[&id],
        )?;
        row.as_ref().map(part_from_row).transpose()
    }

    pub fn cctp_parts_for_deposit(&self, chain: &str, deposit_key: &str) -> Result<Vec<CctpPart>> {
        let mut guard = self.conn()?;
        let rows = guard.client().query(
            &format!(
                "SELECT {PART_COLUMNS} FROM cctp_parts WHERE chain = $1 AND deposit_key = $2 ORDER BY id"
            ),
            &[&chain, &deposit_key],
        )?;
        rows.iter().map(part_from_row).collect()
    }

    pub fn cctp_parts_for_deposits(
        &self,
        chain: &str,
        deposit_keys: &[String],
    ) -> Result<Vec<CctpPart>> {
        let mut guard = self.conn()?;
        let keys: Vec<&str> = deposit_keys.iter().map(String::as_str).collect();
        let rows = guard.client().query(
            &format!(
                "SELECT {PART_COLUMNS} FROM cctp_parts
                 WHERE chain = $1 AND deposit_key = ANY($2) ORDER BY id"
            ),
            &[&chain, &keys],
        )?;
        rows.iter().map(part_from_row).collect()
    }

    pub fn tokens_with_cctp_parts(&self, chain: &str) -> Result<Vec<String>> {
        let mut guard = self.conn()?;
        let rows = guard.client().query(
            "SELECT DISTINCT lower(r.token_address) FROM cctp_parts p
             JOIN deposit_routes r ON r.chain = p.chain AND r.deposit_key = p.deposit_key
             WHERE p.chain = $1 AND p.state <> 'abandoned'",
            &[&chain],
        )?;
        Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
    }

    pub fn cctp_parts_in_state(&self, chain: &str, state: PartState) -> Result<Vec<CctpPart>> {
        let mut guard = self.conn()?;
        let rows = guard.client().query(
            &format!(
                "SELECT {PART_COLUMNS} FROM cctp_parts WHERE chain = $1 AND state = $2 ORDER BY id"
            ),
            &[&chain, &state.as_str()],
        )?;
        rows.iter().map(part_from_row).collect()
    }

    pub fn attested_cctp_parts_for_destination(&self, destination: &str) -> Result<Vec<CctpPart>> {
        let mut guard = self.conn()?;
        let rows = guard.client().query(
            &format!(
                "SELECT {PART_COLUMNS} FROM cctp_parts
                 WHERE destination = $1 AND state = 'attested' ORDER BY id"
            ),
            &[&destination],
        )?;
        rows.iter().map(part_from_row).collect()
    }

    pub fn mark_cctp_part_burned(&self, id: i64, burn: &BurnRecord) -> Result<bool> {
        let mut guard = self.conn()?;
        let n = guard.client().execute(
            "UPDATE cctp_parts
             SET state = 'burned', burn_tx_hash = $2, burn_block_number = $3,
                 burn_block_hash = $4, burned_at = $5, burn_message = $6
             WHERE id = $1 AND state = 'burning'",
            &[
                &id,
                &burn.tx_hash,
                &(burn.block_number as i64),
                &burn.block_hash,
                &(burn.accepted_at as i64),
                &burn.message,
            ],
        )?;
        Ok(n == 1)
    }

    pub fn mark_cctp_part_landed(&self, id: i64, burn: &BurnRecord) -> Result<bool> {
        let mut guard = self.conn()?;
        let n = guard.client().execute(
            "UPDATE cctp_parts
             SET state = 'landed', burn_tx_hash = $2, burn_block_number = $3,
                 burn_block_hash = $4, burned_at = $5, burn_message = $6
             WHERE id = $1 AND state = 'burning'",
            &[
                &id,
                &burn.tx_hash,
                &(burn.block_number as i64),
                &burn.block_hash,
                &(burn.accepted_at as i64),
                &burn.message,
            ],
        )?;
        Ok(n == 1)
    }

    pub fn abandon_cctp_part(&self, id: i64) -> Result<bool> {
        let mut guard = self.conn()?;
        let n = guard.client().execute(
            "UPDATE cctp_parts SET state = 'abandoned' WHERE id = $1 AND state = 'burning'",
            &[&id],
        )?;
        Ok(n == 1)
    }

    pub fn record_cctp_attestation(&self, id: i64, a: &AttestationRecord) -> Result<bool> {
        let mut guard = self.conn()?;
        let n = guard.client().execute(
            "UPDATE cctp_parts
             SET reattestations = reattestations + CASE WHEN state = 'attested' THEN 1 ELSE 0 END,
                 state = 'attested', message = $2, message_hash = $3, nonce = $4,
                 expiration_block = $5, attestation = $6
             WHERE id = $1 AND state IN ('burned', 'attested')",
            &[
                &id,
                &a.message,
                &a.message_hash,
                &a.nonce,
                &(a.expiration_block as i64),
                &a.attestation,
            ],
        )?;
        Ok(n == 1)
    }

    pub fn record_cctp_mint(&self, id: i64, mint: &MintRecord) -> Result<bool> {
        let mut guard = self.conn()?;
        let n = guard.client().execute(
            "UPDATE cctp_parts
             SET state = 'minted', mint_tx_hash = $2, mint_block_number = $3,
                 mint_block_hash = $4, mint_log_index = $5, mint_amount = $6
             WHERE id = $1 AND state = 'attested'",
            &[
                &id,
                &mint.tx_hash,
                &(mint.block_number as i64),
                &mint.block_hash,
                &(mint.log_index as i64),
                &mint.amount,
            ],
        )?;
        Ok(n == 1)
    }

    pub fn committed_cctp_deposits(
        &self,
        chain: Option<&str>,
        token_address: Option<&str>,
    ) -> Result<Vec<CommittedDeposit>> {
        let mut guard = self.conn()?;
        let rows = guard.client().query(
            &format!(
                "SELECT r.chain, r.deposit_key, r.token_address, r.target_snapshot
                 FROM deposit_routes r
                 LEFT JOIN erc20_deposits d
                   ON d.chain = r.chain AND d.tx_hash || ':' || CAST(d.log_index AS TEXT) = r.deposit_key
                 WHERE r.route = 'cctp_burn'
                   AND ($1::TEXT IS NULL OR r.chain = $1::TEXT)
                   AND ($2::TEXT IS NULL OR r.token_address = $2::TEXT)
                   AND COALESCE(d.status, '') <> 'swept'
                   AND EXISTS (SELECT 1 FROM cctp_parts p
                               WHERE p.chain = r.chain AND p.deposit_key = r.deposit_key
                                 AND p.state IN ({COMMITTING_PART_STATES}))
                 ORDER BY r.chain, r.token_address, r.deposit_key"
            ),
            &[&chain, &token_address],
        )?;
        Ok(rows
            .iter()
            .map(|r| CommittedDeposit {
                chain: r.get(0),
                deposit_key: r.get(1),
                token_address: r.get(2),
                target_snapshot: r.get(3),
            })
            .collect())
    }

    pub fn cctp_deposit_committed(&self, chain: &str, deposit_key: &str) -> Result<bool> {
        let mut guard = self.conn()?;
        let mut tx = guard.client().transaction()?;
        let committed = has_committing_part(&mut tx, chain, deposit_key)?;
        tx.commit()?;
        Ok(committed)
    }

    pub fn create_cctp_relay_intent(&self, new: &NewRelayIntent) -> Result<i64> {
        let mut guard = self.conn()?;
        let row = guard.client().query_one(
            "INSERT INTO cctp_relay_intents (chain, part_id, relayer, state)
             VALUES ($1, $2, $3, 'pending') RETURNING id",
            &[&new.chain, &new.part_id, &new.relayer],
        )?;
        Ok(row.get(0))
    }

    pub fn set_cctp_relay_intent_signed(&self, id: i64, nonce: u64, tx: &IntentTx) -> Result<()> {
        let mut guard = self.conn()?;
        let mut t = guard.client().transaction()?;
        let row = t.query_one(
            "SELECT txs FROM cctp_relay_intents WHERE id = $1 FOR UPDATE",
            &[&id],
        )?;
        let existing: String = row.get(0);
        let mut txs: Vec<IntentTx> = serde_json::from_str(&existing)?;
        txs.push(tx.clone());
        t.execute(
            "UPDATE cctp_relay_intents
             SET nonce = COALESCE(nonce, $2), tx_hash = $3, raw_tx = $4, txs = $5,
                 passes = 0, gone_block = 0
             WHERE id = $1",
            &[
                &id,
                &(nonce as i64),
                &tx.hash,
                &tx.raw,
                &serde_json::to_string(&txs)?,
            ],
        )?;
        t.commit()?;
        Ok(())
    }

    pub fn close_cctp_relay_intent(&self, id: i64, state: &str) -> Result<bool> {
        if !RELAY_FINAL_STATES.contains(&state) {
            bail!("{state:?} is not a state a relay intent is closed in");
        }
        let mut guard = self.conn()?;
        let n = guard.client().execute(
            "UPDATE cctp_relay_intents SET state = $2
             WHERE id = $1 AND state IN ('pending', 'review_gone')",
            &[&id, &state],
        )?;
        Ok(n == 1)
    }

    /// A relay intent sent to review: it is watched (`review_gone`) from `block`.
    pub fn mark_cctp_relay_review_gone(&self, id: i64, block: u64) -> Result<bool> {
        let mut guard = self.conn()?;
        let n = guard.client().execute(
            "UPDATE cctp_relay_intents SET state = 'review_gone', gone_block = $2
             WHERE id = $1 AND state = 'pending'",
            &[&id, &(block as i64)],
        )?;
        Ok(n == 1)
    }

    pub fn cctp_relay_intents_in_state(
        &self,
        chain: &str,
        state: &str,
    ) -> Result<Vec<RelayIntent>> {
        let mut guard = self.conn()?;
        let rows = guard.client().query(
            &format!(
                "SELECT {RELAY_COLUMNS} FROM cctp_relay_intents
                 WHERE chain = $1 AND state = $2 ORDER BY id"
            ),
            &[&chain, &state],
        )?;
        rows.iter().map(relay_from_row).collect()
    }

    pub fn open_cctp_relay_intent(&self, chain: &str) -> Result<Option<RelayIntent>> {
        let mut guard = self.conn()?;
        let row = guard.client().query_opt(
            &format!(
                "SELECT {RELAY_COLUMNS} FROM cctp_relay_intents WHERE chain = $1 AND state = 'pending'"
            ),
            &[&chain],
        )?;
        row.as_ref().map(relay_from_row).transpose()
    }

    pub fn bump_cctp_relay_intent_passes(&self, id: i64) -> Result<u64> {
        let mut guard = self.conn()?;
        let row = guard.client().query_one(
            "UPDATE cctp_relay_intents SET passes = passes + 1 WHERE id = $1 RETURNING passes",
            &[&id],
        )?;
        let passes: i64 = row.get(0);
        Ok(passes as u64)
    }

    pub fn note_cctp_relay_nonce_used_block(&self, id: i64, block: u64) -> Result<u64> {
        let mut guard = self.conn()?;
        let row = guard.client().query_one(
            "UPDATE cctp_relay_intents
             SET gone_block = CASE WHEN gone_block = 0 THEN $2 ELSE gone_block END
             WHERE id = $1 RETURNING gone_block",
            &[&id, &(block as i64)],
        )?;
        let first: i64 = row.get(0);
        Ok(first as u64)
    }

    pub fn highest_cctp_relay_nonce(&self, chain: &str) -> Result<Option<u64>> {
        let mut guard = self.conn()?;
        let row = guard.client().query_one(
            "SELECT MAX(nonce) FROM cctp_relay_intents WHERE chain = $1",
            &[&chain],
        )?;
        let n: Option<i64> = row.get(0);
        Ok(n.map(|n| n as u64))
    }

    pub fn cctp_relay_intents_for_part(&self, part_id: i64) -> Result<Vec<RelayIntent>> {
        let mut guard = self.conn()?;
        let rows = guard.client().query(
            &format!(
                "SELECT {RELAY_COLUMNS} FROM cctp_relay_intents WHERE part_id = $1 ORDER BY id"
            ),
            &[&part_id],
        )?;
        rows.iter().map(relay_from_row).collect()
    }
}

/// A deposit is committed to a `cctp_burn` target once a part exists whose burn
/// may have left the address, or has: any state but abandoned.
fn has_committing_part(
    tx: &mut postgres::Transaction<'_>,
    chain: &str,
    deposit_key: &str,
) -> Result<bool> {
    let row = tx.query_one(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM cctp_parts
             WHERE chain = $1 AND deposit_key = $2 AND state IN ({COMMITTING_PART_STATES}))"
        ),
        &[&chain, &deposit_key],
    )?;
    Ok(row.get(0))
}
