//! The SQLite arm of the `cctp_burn` store (amendment 0008, F-005). Child of
//! [`super`] (the SQLite backend) so it can use its writer and read pool.

use super::{atomically, Db};
use crate::db::cctp::{
    AttestationRecord, BurnRecord, CctpParams, CctpPart, CommittedDeposit, DepositRoute,
    MintRecord, NewCctpPart, NewRelayIntent, PartState, RelayIntent, RouteChange, RouteFix,
    SenderVerdict, COMMITTING_PART_STATES, RELAY_FINAL_STATES,
};
use crate::db::IntentTx;
use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};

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

fn conversion_error(what: &str, e: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::other(format!("{what}: {e}"))),
    )
}

fn part_from_row(r: &Row<'_>) -> rusqlite::Result<CctpPart> {
    let state: String = r.get(5)?;
    let burn_tx_hash: Option<String> = r.get(18)?;
    let burn = match burn_tx_hash {
        Some(tx_hash) => Some(BurnRecord {
            tx_hash,
            block_number: r.get::<_, i64>(19)? as u64,
            block_hash: r.get(20)?,
            accepted_at: r.get::<_, i64>(21)? as u64,
            message: r.get::<_, Option<String>>(33)?.unwrap_or_default(),
        }),
        None => None,
    };
    let message: Option<String> = r.get(22)?;
    let attestation = match message {
        Some(message) => Some(AttestationRecord {
            message,
            message_hash: r.get(23)?,
            nonce: r.get(24)?,
            expiration_block: r.get::<_, i64>(25)? as u64,
            attestation: r.get(26)?,
        }),
        None => None,
    };
    let mint_tx_hash: Option<String> = r.get(28)?;
    let mint = match mint_tx_hash {
        Some(tx_hash) => Some(MintRecord {
            tx_hash,
            block_number: r.get::<_, i64>(29)? as u64,
            block_hash: r.get(30)?,
            log_index: r.get::<_, i64>(31)? as u64,
            amount: r.get(32)?,
        }),
        None => None,
    };
    Ok(CctpPart {
        id: r.get(0)?,
        chain: r.get(1)?,
        deposit_key: r.get(2)?,
        part_index: r.get::<_, i64>(3)? as u64,
        amount: r.get(4)?,
        state: PartState::parse(&state).map_err(|e| conversion_error("part state", e))?,
        burn_intent_id: r.get(6)?,
        dest_head: r.get::<_, i64>(7)? as u64,
        params: CctpParams {
            token_messenger: r.get(8)?,
            message_transmitter: r.get(9)?,
            destination: r.get(10)?,
            destination_token: r.get(11)?,
            mint_recipient: r.get(12)?,
            source_domain: r.get::<_, i64>(13)? as u32,
            destination_domain: r.get::<_, i64>(14)? as u32,
            attestation_url: r.get(15)?,
            min_finality_threshold: r.get::<_, i64>(16)? as u32,
            max_fee: r.get(17)?,
        },
        burn,
        attestation,
        reattestations: r.get::<_, i64>(27)? as u64,
        mint,
    })
}

fn relay_from_row(r: &Row<'_>) -> rusqlite::Result<RelayIntent> {
    let txs: String = r.get(8)?;
    Ok(RelayIntent {
        id: r.get(0)?,
        chain: r.get(1)?,
        part_id: r.get(2)?,
        relayer: r.get(3)?,
        state: r.get(4)?,
        tx_hash: r.get(5)?,
        nonce: r.get::<_, Option<i64>>(6)?.map(|n| n as u64),
        raw_tx: r.get(7)?,
        txs: serde_json::from_str(&txs).map_err(|e| conversion_error("relay intent txs", e))?,
        passes: r.get::<_, i64>(9)? as u64,
        gone_block: r.get::<_, i64>(10)? as u64,
    })
}

/// A deposit is committed to a `cctp_burn` target once a part exists whose burn
/// may have left the address, or has: any state but abandoned.
fn has_committing_part(conn: &Connection, chain: &str, deposit_key: &str) -> Result<bool> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM cctp_parts
             WHERE chain = ?1 AND deposit_key = ?2 AND state IN ({COMMITTING_PART_STATES}))"
        ),
        params![chain, deposit_key],
        |r| r.get::<_, bool>(0),
    )?)
}

impl Db {
    pub fn get_deposit_route(
        &self,
        chain: &str,
        deposit_key: &str,
    ) -> Result<Option<DepositRoute>> {
        let conn = self.read.get()?;
        let row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT route, target_snapshot FROM deposit_routes
                 WHERE chain = ?1 AND deposit_key = ?2",
                params![chain, deposit_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(route, snapshot)| DepositRoute::from_columns(&route, snapshot))
            .transpose()
    }

    pub fn fix_deposit_route(
        &self,
        chain: &str,
        deposit_key: &str,
        token_address: &str,
        wanted: &DepositRoute,
    ) -> Result<RouteFix> {
        let (chain, key, token) = (
            chain.to_string(),
            deposit_key.to_string(),
            token_address.to_string(),
        );
        let wanted = wanted.clone();
        self.with_write(move |conn| {
            atomically(conn, |conn| {
                let existing: Option<(String, Option<String>)> = conn
                    .query_row(
                        "SELECT route, target_snapshot FROM deposit_routes
                         WHERE chain = ?1 AND deposit_key = ?2",
                        params![chain, key],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((route, snapshot)) = existing else {
                    conn.execute(
                        "INSERT INTO deposit_routes (chain, deposit_key, token_address, route, target_snapshot)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![chain, key, token, wanted.route.as_str(), wanted.target_snapshot],
                    )?;
                    return Ok(RouteFix {
                        effective: wanted.clone(),
                        change: RouteChange::Recorded,
                    });
                };
                let old = DepositRoute::from_columns(&route, snapshot)?;
                if old == wanted {
                    return Ok(RouteFix {
                        effective: old,
                        change: RouteChange::Unchanged,
                    });
                }
                if old.route == crate::db::Route::CctpBurn && !has_committing_part(conn, &chain, &key)? {
                    conn.execute(
                        "UPDATE deposit_routes SET route = ?3, target_snapshot = ?4
                         WHERE chain = ?1 AND deposit_key = ?2",
                        params![chain, key, wanted.route.as_str(), wanted.target_snapshot],
                    )?;
                    return Ok(RouteFix {
                        effective: wanted.clone(),
                        change: RouteChange::Replaced { from: old },
                    });
                }
                Ok(RouteFix {
                    effective: old,
                    change: RouteChange::Kept,
                })
            })
        })
    }

    pub fn get_sender_verdict(
        &self,
        chain: &str,
        deposit_key: &str,
    ) -> Result<Option<SenderVerdict>> {
        let conn = self.read.get()?;
        let verdict: Option<String> = conn
            .query_row(
                "SELECT verdict FROM sender_verdicts WHERE chain = ?1 AND deposit_key = ?2",
                params![chain, deposit_key],
                |r| r.get(0),
            )
            .optional()?;
        verdict.map(|v| SenderVerdict::parse(&v)).transpose()
    }

    pub fn record_sender_verdict(
        &self,
        chain: &str,
        deposit_key: &str,
        verdict: SenderVerdict,
    ) -> Result<SenderVerdict> {
        let (chain, key) = (chain.to_string(), deposit_key.to_string());
        self.with_write(move |conn| {
            atomically(conn, |conn| {
                conn.execute(
                    "INSERT INTO sender_verdicts (chain, deposit_key, verdict) VALUES (?1, ?2, ?3)
                     ON CONFLICT DO NOTHING",
                    params![chain, key, verdict.as_str()],
                )?;
                let stored: String = conn.query_row(
                    "SELECT verdict FROM sender_verdicts WHERE chain = ?1 AND deposit_key = ?2",
                    params![chain, key],
                    |r| r.get(0),
                )?;
                SenderVerdict::parse(&stored)
            })
        })
    }

    pub fn create_cctp_part(&self, new: &NewCctpPart) -> Result<i64> {
        let new = new.clone();
        self.with_write(move |conn| {
            conn.execute(
                "INSERT INTO cctp_parts
                 (chain, deposit_key, part_index, amount, state, burn_intent_id, dest_head,
                  token_messenger, message_transmitter, destination, destination_token,
                  mint_recipient, source_domain, destination_domain, attestation_url,
                  min_finality_threshold, max_fee)
                 VALUES (?1, ?2, ?3, ?4, 'burning', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    new.chain,
                    new.deposit_key,
                    new.part_index as i64,
                    new.amount,
                    new.burn_intent_id,
                    new.dest_head as i64,
                    new.params.token_messenger,
                    new.params.message_transmitter,
                    new.params.destination,
                    new.params.destination_token,
                    new.params.mint_recipient,
                    new.params.source_domain as i64,
                    new.params.destination_domain as i64,
                    new.params.attestation_url,
                    new.params.min_finality_threshold as i64,
                    new.params.max_fee,
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn get_cctp_part(&self, id: i64) -> Result<Option<CctpPart>> {
        let conn = self.read.get()?;
        Ok(conn
            .query_row(
                &format!("SELECT {PART_COLUMNS} FROM cctp_parts WHERE id = ?1"),
                params![id],
                part_from_row,
            )
            .optional()?)
    }

    pub fn cctp_parts_for_deposit(&self, chain: &str, deposit_key: &str) -> Result<Vec<CctpPart>> {
        let conn = self.read.get()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {PART_COLUMNS} FROM cctp_parts WHERE chain = ?1 AND deposit_key = ?2 ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![chain, deposit_key], part_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn cctp_parts_for_deposits(
        &self,
        chain: &str,
        deposit_keys: &[String],
    ) -> Result<Vec<CctpPart>> {
        let conn = self.read.get()?;
        let marks: Vec<String> = (0..deposit_keys.len())
            .map(|i| format!("?{}", i + 2))
            .collect();
        let mut stmt = conn.prepare(&format!(
            "SELECT {PART_COLUMNS} FROM cctp_parts
             WHERE chain = ?1 AND deposit_key IN ({}) ORDER BY id",
            marks.join(", ")
        ))?;
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&chain];
        values.extend(deposit_keys.iter().map(|k| k as &dyn rusqlite::ToSql));
        let rows = stmt.query_map(values.as_slice(), part_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn tokens_with_cctp_parts(&self, chain: &str) -> Result<Vec<String>> {
        let conn = self.read.get()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT lower(r.token_address) FROM cctp_parts p
             JOIN deposit_routes r ON r.chain = p.chain AND r.deposit_key = p.deposit_key
             WHERE p.chain = ?1 AND p.state <> 'abandoned'",
        )?;
        let rows = stmt.query_map(params![chain], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    pub fn cctp_parts_in_state(&self, chain: &str, state: PartState) -> Result<Vec<CctpPart>> {
        let conn = self.read.get()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {PART_COLUMNS} FROM cctp_parts WHERE chain = ?1 AND state = ?2 ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![chain, state.as_str()], part_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn attested_cctp_parts_for_destination(&self, destination: &str) -> Result<Vec<CctpPart>> {
        let conn = self.read.get()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {PART_COLUMNS} FROM cctp_parts
             WHERE destination = ?1 AND state = 'attested' ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![destination], part_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn mark_cctp_part_burned(&self, id: i64, burn: &BurnRecord) -> Result<bool> {
        let burn = burn.clone();
        self.with_write(move |conn| {
            let n = conn.execute(
                "UPDATE cctp_parts
                 SET state = 'burned', burn_tx_hash = ?2, burn_block_number = ?3,
                     burn_block_hash = ?4, burned_at = ?5, burn_message = ?6
                 WHERE id = ?1 AND state = 'burning'",
                params![
                    id,
                    burn.tx_hash,
                    burn.block_number as i64,
                    burn.block_hash,
                    burn.accepted_at as i64,
                    burn.message
                ],
            )?;
            Ok(n == 1)
        })
    }

    pub fn mark_cctp_part_landed(&self, id: i64, burn: &BurnRecord) -> Result<bool> {
        let burn = burn.clone();
        self.with_write(move |conn| {
            let n = conn.execute(
                "UPDATE cctp_parts
                 SET state = 'landed', burn_tx_hash = ?2, burn_block_number = ?3,
                     burn_block_hash = ?4, burned_at = ?5, burn_message = ?6
                 WHERE id = ?1 AND state = 'burning'",
                params![
                    id,
                    burn.tx_hash,
                    burn.block_number as i64,
                    burn.block_hash,
                    burn.accepted_at as i64,
                    burn.message
                ],
            )?;
            Ok(n == 1)
        })
    }

    pub fn abandon_cctp_part(&self, id: i64) -> Result<bool> {
        self.with_write(move |conn| {
            let n = conn.execute(
                "UPDATE cctp_parts SET state = 'abandoned' WHERE id = ?1 AND state = 'burning'",
                params![id],
            )?;
            Ok(n == 1)
        })
    }

    pub fn record_cctp_attestation(&self, id: i64, a: &AttestationRecord) -> Result<bool> {
        let a = a.clone();
        self.with_write(move |conn| {
            let n = conn.execute(
                "UPDATE cctp_parts
                 SET reattestations = reattestations + (state = 'attested'),
                     state = 'attested', message = ?2, message_hash = ?3, nonce = ?4,
                     expiration_block = ?5, attestation = ?6
                 WHERE id = ?1 AND state IN ('burned', 'attested')",
                params![
                    id,
                    a.message,
                    a.message_hash,
                    a.nonce,
                    a.expiration_block as i64,
                    a.attestation
                ],
            )?;
            Ok(n == 1)
        })
    }

    pub fn record_cctp_mint(&self, id: i64, mint: &MintRecord) -> Result<bool> {
        let mint = mint.clone();
        self.with_write(move |conn| {
            let n = conn.execute(
                "UPDATE cctp_parts
                 SET state = 'minted', mint_tx_hash = ?2, mint_block_number = ?3,
                     mint_block_hash = ?4, mint_log_index = ?5, mint_amount = ?6
                 WHERE id = ?1 AND state = 'attested'",
                params![
                    id,
                    mint.tx_hash,
                    mint.block_number as i64,
                    mint.block_hash,
                    mint.log_index as i64,
                    mint.amount
                ],
            )?;
            Ok(n == 1)
        })
    }

    pub fn committed_cctp_deposits(
        &self,
        chain: Option<&str>,
        token_address: Option<&str>,
    ) -> Result<Vec<CommittedDeposit>> {
        let conn = self.read.get()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT r.chain, r.deposit_key, r.token_address, r.target_snapshot
             FROM deposit_routes r
             LEFT JOIN erc20_deposits d
               ON d.chain = r.chain AND d.tx_hash || ':' || d.log_index = r.deposit_key
             WHERE r.route = 'cctp_burn'
               AND (?1 IS NULL OR r.chain = ?1)
               AND (?2 IS NULL OR r.token_address = ?2)
               AND COALESCE(d.status, '') <> 'swept'
               AND EXISTS (SELECT 1 FROM cctp_parts p
                           WHERE p.chain = r.chain AND p.deposit_key = r.deposit_key
                             AND p.state IN ({COMMITTING_PART_STATES}))
             ORDER BY r.chain, r.token_address, r.deposit_key"
        ))?;
        let rows = stmt.query_map(params![chain, token_address], |r| {
            Ok(CommittedDeposit {
                chain: r.get(0)?,
                deposit_key: r.get(1)?,
                token_address: r.get(2)?,
                target_snapshot: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn cctp_deposit_committed(&self, chain: &str, deposit_key: &str) -> Result<bool> {
        let conn = self.read.get()?;
        has_committing_part(&conn, chain, deposit_key)
    }

    pub fn create_cctp_relay_intent(&self, new: &NewRelayIntent) -> Result<i64> {
        let new = new.clone();
        self.with_write(move |conn| {
            conn.execute(
                "INSERT INTO cctp_relay_intents (chain, part_id, relayer, state)
                 VALUES (?1, ?2, ?3, 'pending')",
                params![new.chain, new.part_id, new.relayer],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn set_cctp_relay_intent_signed(&self, id: i64, nonce: u64, tx: &IntentTx) -> Result<()> {
        let tx = tx.clone();
        self.with_write(move |conn| {
            atomically(conn, |conn| {
                let existing: String = conn.query_row(
                    "SELECT txs FROM cctp_relay_intents WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                let mut txs: Vec<IntentTx> = serde_json::from_str(&existing)?;
                txs.push(tx.clone());
                conn.execute(
                    "UPDATE cctp_relay_intents
                     SET nonce = COALESCE(nonce, ?2), tx_hash = ?3, raw_tx = ?4, txs = ?5,
                         passes = 0, gone_block = 0
                     WHERE id = ?1",
                    params![
                        id,
                        nonce as i64,
                        tx.hash,
                        tx.raw,
                        serde_json::to_string(&txs)?
                    ],
                )?;
                Ok(())
            })
        })
    }

    pub fn close_cctp_relay_intent(&self, id: i64, state: &str) -> Result<bool> {
        if !RELAY_FINAL_STATES.contains(&state) {
            bail!("{state:?} is not a state a relay intent is closed in");
        }
        let state = state.to_string();
        self.with_write(move |conn| {
            let n = conn.execute(
                "UPDATE cctp_relay_intents SET state = ?2
                 WHERE id = ?1 AND state IN ('pending', 'review_gone')",
                params![id, state],
            )?;
            Ok(n == 1)
        })
    }

    /// A relay intent sent to review: it is watched (`review_gone`) from `block`.
    pub fn mark_cctp_relay_review_gone(&self, id: i64, block: u64) -> Result<bool> {
        self.with_write(move |conn| {
            let n = conn.execute(
                "UPDATE cctp_relay_intents SET state = 'review_gone', gone_block = ?2
                 WHERE id = ?1 AND state = 'pending'",
                params![id, block as i64],
            )?;
            Ok(n == 1)
        })
    }

    pub fn cctp_relay_intents_in_state(
        &self,
        chain: &str,
        state: &str,
    ) -> Result<Vec<RelayIntent>> {
        let conn = self.read.get()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RELAY_COLUMNS} FROM cctp_relay_intents
             WHERE chain = ?1 AND state = ?2 ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![chain, state], relay_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| anyhow!(e))
    }

    pub fn open_cctp_relay_intent(&self, chain: &str) -> Result<Option<RelayIntent>> {
        let conn = self.read.get()?;
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {RELAY_COLUMNS} FROM cctp_relay_intents
                     WHERE chain = ?1 AND state = 'pending'"
                ),
                params![chain],
                relay_from_row,
            )
            .optional()?)
    }

    pub fn bump_cctp_relay_intent_passes(&self, id: i64) -> Result<u64> {
        self.with_write(move |conn| {
            conn.execute(
                "UPDATE cctp_relay_intents SET passes = passes + 1 WHERE id = ?1",
                params![id],
            )?;
            let passes: i64 = conn.query_row(
                "SELECT passes FROM cctp_relay_intents WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            Ok(passes as u64)
        })
    }

    pub fn note_cctp_relay_nonce_used_block(&self, id: i64, block: u64) -> Result<u64> {
        self.with_write(move |conn| {
            conn.execute(
                "UPDATE cctp_relay_intents SET gone_block = ?2 WHERE id = ?1 AND gone_block = 0",
                params![id, block as i64],
            )?;
            let first: i64 = conn.query_row(
                "SELECT gone_block FROM cctp_relay_intents WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            Ok(first as u64)
        })
    }

    pub fn highest_cctp_relay_nonce(&self, chain: &str) -> Result<Option<u64>> {
        let conn = self.read.get()?;
        let n: Option<i64> = conn.query_row(
            "SELECT MAX(nonce) FROM cctp_relay_intents WHERE chain = ?1",
            params![chain],
            |r| r.get(0),
        )?;
        Ok(n.map(|n| n as u64))
    }

    pub fn cctp_relay_intents_for_part(&self, part_id: i64) -> Result<Vec<RelayIntent>> {
        let conn = self.read.get()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {RELAY_COLUMNS} FROM cctp_relay_intents WHERE part_id = ?1 ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![part_id], relay_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| anyhow!(e))
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    const PART: &str = "INSERT INTO cctp_parts
        (chain, deposit_key, part_index, amount, state, burn_intent_id, dest_head,
         token_messenger, message_transmitter, destination, destination_token, mint_recipient,
         source_domain, destination_domain, attestation_url, min_finality_threshold, max_fee,
         burn_tx_hash, burn_block_number, burn_block_hash, burned_at)
        VALUES ('base', ?3, 0, '5000000', ?1, ?2, 100, '0xm', '0xt', 'polygon', '0xdt',
                '0xr', 6, 7, 'https://attestation.example.invalid', 2000, '0',
                '0xburn', 41, '0xblock', 1700000000)";

    fn intent(conn: &Connection, n: i64) -> i64 {
        conn.execute(
            "INSERT INTO sweep_intents
             (chain, account_id, address, token_address, group_key, keys, part_index, amount,
              target, state)
             VALUES ('base', ?1, '0xa', '0xusdc', 'g', '[\"0xd:1\"]', 0, '5000000', '0xm',
                     'succeeded')",
            [format!("acct-{n}")],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// V7 rebuilds cctp_parts to widen its state CHECK with `landed` (INV-5) and
    /// add `burn_message`: a V6 store's rows, references, indexes and trigger
    /// come through unchanged.
    #[test]
    fn v7_keeps_v6_parts_and_admits_the_landed_state() {
        let mut conn = Connection::open_in_memory().unwrap();
        let migrations = crate::db::migrations();
        migrations.to_version(&mut conn, 6).unwrap();
        let i0 = intent(&conn, 0);
        conn.execute(PART, rusqlite::params!["burned", i0, "0xd:1"])
            .unwrap();
        let part: i64 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO cctp_relay_intents (chain, part_id, relayer, state)
             VALUES ('polygon', ?1, '0xrelayer', 'pending')",
            [part],
        )
        .unwrap();
        let i1 = intent(&conn, 1);
        assert!(
            conn.execute(PART, rusqlite::params!["landed", i1, "0xd:2"])
                .is_err(),
            "V6 has five states"
        );

        migrations.to_latest(&mut conn).unwrap();
        let row: (i64, String, String, i64, Option<String>) = conn
            .query_row(
                "SELECT id, state, burn_tx_hash, burn_block_number, burn_message FROM cctp_parts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(row, (part, "burned".into(), "0xburn".into(), 41, None));
        let relayed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM cctp_relay_intents r JOIN cctp_parts p ON p.id = r.part_id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(relayed, 1);
        // The relay intent came through with its id, and its table's rules.
        assert!(conn
            .execute(
                "UPDATE cctp_relay_intents SET part_id = part_id + 1 WHERE part_id = ?1",
                [part]
            )
            .is_err());
        assert!(
            conn.execute(
                "INSERT INTO cctp_relay_intents (chain, part_id, relayer, state)
                 VALUES ('polygon', ?1, '0xrelayer', 'pending')",
                [part],
            )
            .is_err(),
            "one open relay intent per destination"
        );
        assert!(
            conn.execute(
                "INSERT INTO cctp_relay_intents (chain, part_id, relayer, state)
                 VALUES ('othernet', 999, '0xrelayer', 'pending')",
                [],
            )
            .is_err(),
            "a relay intent's part exists"
        );

        // `landed` is admitted; nothing outside the six states is.
        conn.execute(PART, rusqlite::params!["landed", i1, "0xd:3"])
            .unwrap();
        let i2 = intent(&conn, 2);
        assert!(conn
            .execute(PART, rusqlite::params!["lost", i2, "0xd:4"])
            .is_err());
        // The indexes and the trigger are back.
        assert!(
            conn.execute(PART, rusqlite::params!["burning", i0, "0xd:5"])
                .is_err(),
            "one part per burn intent"
        );
        assert!(conn
            .execute("UPDATE cctp_parts SET amount = '1' WHERE id = ?1", [part])
            .is_err());
        let next: i64 = {
            conn.execute(PART, rusqlite::params!["abandoned", i2, "0xd:6"])
                .unwrap();
            conn.last_insert_rowid()
        };
        assert!(next > part, "ids keep counting up");
    }
}
