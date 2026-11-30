//! A `cctp_burn` deposit's `deposit_swept` (amendment 0008 A6, `REQ-WH-12`,
//! contract 1.1.0; F-005 T-005-10), and its move from `burned` to `swept`.
//!
//! Once per pass, after the mint lookup, every `burned` deposit of this
//! network whose every part not abandoned is `minted` is settled: it becomes
//! `swept` in the same store transaction that writes its `deposit_swept`
//! outbox rows, one for the registration's webhook and one for the target's
//! notify URL when it has one (`REQ-WH-7`, `REQ-WH-10`). The store checks the
//! parts again in that transaction ([`crate::db::Db::settle_minted_cctp_deposit`]),
//! so a deposit is settled once, and a `landed` part (or any part still in
//! flight) blocks it. Before that, the mints must add up to the deposit's
//! amount (a zero maximum fee is the only case built), the deposit must have
//! no recorded sweep, and its token's target must still be `cctp_burn`; a
//! deposit held back for any of these stays `burned` and is logged as an
//! error at most hourly. Nothing else settles a `burned` deposit: the transfer
//! paths of the store refuse one.
//!
//! **The body.** The top-level fields describe the deposit on its own network
//! (`chain`, `token_address`, `amount`), as for a transfer. The top-level
//! `sweep_tx_hash` is the first part's burn (`REQ-WH-4`), never its approval.
//! `sweeps[]` has one entry per minted part, in part order, each the mint on
//! the destination: its transaction, coordinate (`REQ-SW-10`) and minted
//! amount, with `sweep_target` the mint recipient, `sweep_network` the
//! destination and `burn_tx_hash` that part's burn. A deposit swept by a
//! transfer keeps the 1.0.0 body exactly ([`Sweeper::erc20_swept_payload`]).
//!
//! **Enabling.** No switch in code gates this: `REQ-WH-12` gates enabling a
//! `cctp_burn` target, a configuration step, on every consumer confirming
//! 1.1.0 (the rollout gate, T-005-12). A network with no `cctp_burn` target
//! and no part never reads the store here.

use super::{Sweeper, NOTIFY_EVENT_KEY};
use crate::config::TargetKind;
use crate::db::{CctpPart, Erc20Deposit, Erc20Settlement, OutboxEntry, PartState};
use alloy::primitives::U256;
use anyhow::{anyhow, Result};
use std::str::FromStr;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

/// A held-back settlement is logged at most this often per deposit and reason.
const HOLD_LOG_EVERY: Duration = Duration::from_secs(60 * 60);
const HOLD_SWEEPS: &str = "recorded_sweeps";
const HOLD_SUM: &str = "minted_total";
const HOLD_TARGET: &str = "target_kind";

/// What the minted parts minted, in all.
fn minted_total(parts: &[CctpPart]) -> Result<U256> {
    let mut total = U256::ZERO;
    for part in parts {
        let mint = part
            .mint
            .as_ref()
            .ok_or_else(|| anyhow!("part {} has no mint recorded", part.part_index))?;
        total += U256::from_str(&mint.amount)?;
    }
    Ok(total)
}

impl Sweeper {
    /// One pass: settles every `burned` deposit whose parts are all minted.
    /// A deposit's trouble is that deposit's.
    pub(super) async fn settle_minted_deposits(&self) -> Result<()> {
        if !self.network_may_have_parts() {
            return Ok(());
        }
        let chain = self.chain.name.clone();
        let burned = self
            .db
            .blocking(move |db| db.get_burned_erc20_deposits(&chain))
            .await?;
        for deposit in &burned {
            if let Err(e) = self.settle_minted_deposit(deposit).await {
                warn!(
                    "[{}] deposit {} not settled by its mints this pass: {e:#}",
                    self.chain.name, deposit.key
                );
            }
        }
        Ok(())
    }

    /// One `burned` deposit: settled when every part not abandoned is minted.
    /// True when it moved to `swept` now.
    pub(crate) async fn settle_minted_deposit(&self, deposit: &Erc20Deposit) -> Result<bool> {
        let (c, k) = (self.chain.name.clone(), deposit.key.clone());
        let (parts, sweeps) = self
            .db
            .blocking(move |db| Ok((db.cctp_parts_for_deposit(&c, &k)?, db.get_sweeps(&c, &k)?)))
            .await?;
        let mut minted: Vec<CctpPart> = parts
            .into_iter()
            .filter(|p| p.state != PartState::Abandoned)
            .collect();
        if minted.is_empty() || minted.iter().any(|p| p.state != PartState::Minted) {
            debug!(
                "[{}] deposit {} waits for its mints ({} part(s) not abandoned)",
                self.chain.name,
                deposit.key,
                minted.len()
            );
            return Ok(false);
        }
        if !sweeps.is_empty() {
            // `remaining_owed` refuses this mix too: the amount would be paid twice.
            if self.hold_logged_now(&deposit.key, HOLD_SWEEPS) {
                error!(
                    "[{}] burned deposit {} has {} recorded sweep(s) beside its minted parts; not settled, an operator looks at it",
                    self.chain.name,
                    deposit.key,
                    sweeps.len()
                );
            }
            return Ok(false);
        }
        minted.sort_by_key(|p| p.part_index);

        // The mints must add up to what the deposit is owed: each part's mint
        // is its burn less the fee executed (`REQ-SW-18`), and only a zero
        // maximum fee is built (`REQ-SW-6`), so the minted total is the
        // deposit's amount. Anything else is not reported as its sweep.
        let minted_total = minted_total(&minted)?;
        let owed = U256::from_str(&deposit.amount)?;
        if minted_total != owed {
            if self.hold_logged_now(&deposit.key, HOLD_SUM) {
                error!(
                    "[{}] burned deposit {} has mints adding up to {minted_total}, not its amount {owed}; not settled, an operator looks at it",
                    self.chain.name, deposit.key
                );
            }
            return Ok(false);
        }

        // The notify URL is the deposit's `cctp_burn` target's. A burned
        // deposit's target can't be dropped or changed in kind (REQ-SW-19, at
        // load), so anything else is not guessed at.
        let target = self.chain.target_for_token(&deposit.token_address);
        if target.kind != TargetKind::CctpBurn {
            if self.hold_logged_now(&deposit.key, HOLD_TARGET) {
                error!(
                    "[{}] burned deposit {} has token {} whose target is no longer cctp_burn; not settled",
                    self.chain.name, deposit.key, deposit.token_address
                );
            }
            return Ok(false);
        }

        let (address_str, webhook_url) = {
            let r = deposit.account_id.clone();
            self.db
                .blocking(move |db| {
                    let account = db.get_account_by_id(&r)?;
                    Ok((
                        account.map(|(_, address, _)| address),
                        db.get_webhook_url(&r)?,
                    ))
                })
                .await?
        };
        let address_str =
            address_str.ok_or_else(|| anyhow!("registration {} not found", deposit.account_id))?;
        let token_decimals = self.token_decimals(deposit).await?;
        let webhook_id = format!("{}:{}", self.chain.name, deposit.key);
        let payload = self
            .cctp_swept_payload(&webhook_id, &address_str, deposit, token_decimals, &minted)?
            .to_string();
        let outbox = webhook_url.map(|webhook_url| OutboxEntry {
            id: webhook_id.clone(),
            event: "deposit_swept".to_string(),
            registration_id: deposit.account_id.clone(),
            webhook_url,
            payload: payload.clone(),
        });
        let notify = target.notify_url.as_ref().map(|url| OutboxEntry {
            id: webhook_id.clone(),
            event: NOTIFY_EVENT_KEY.to_string(),
            registration_id: deposit.account_id.clone(),
            webhook_url: url.clone(),
            payload: payload.clone(),
        });
        let settlement = Erc20Settlement {
            key: deposit.key.clone(),
            outbox,
            notify,
        };
        let count = minted.len() as u64;
        let c = self.chain.name.clone();
        let settled = self
            .db
            .blocking(move |db| db.settle_minted_cctp_deposit(&c, &settlement, count))
            .await?;
        let Some(enqueued) = settled else {
            debug!(
                "[{}] deposit {} was not settled: the store's check of its parts did not pass",
                self.chain.name, deposit.key
            );
            return Ok(false);
        };
        self.settle_holds
            .lock()
            .unwrap()
            .retain(|(key, _), _| key != &deposit.key);
        info!(
            "[{}] deposit {} is swept by its {} mint(s) on {}; deposit_swept 1.1.0 queued ({} row(s))",
            self.chain.name, deposit.key, count, minted[0].params.destination, enqueued
        );
        if enqueued > 0 {
            self.deliverer.notify_worker();
        }
        Ok(true)
    }

    /// Whether to log, now, why a deposit is held back: the first time, then
    /// at most every [`HOLD_LOG_EVERY`] per deposit and reason.
    fn hold_logged_now(&self, key: &str, reason: &'static str) -> bool {
        let now = Instant::now();
        let mut holds = self.settle_holds.lock().unwrap();
        match holds.get(&(key.to_string(), reason)) {
            Some(last) if now.duration_since(*last) < HOLD_LOG_EVERY => false,
            _ => {
                holds.insert((key.to_string(), reason), now);
                true
            }
        }
    }

    /// Test-only: forget when the holds were logged, as if an hour had passed.
    #[cfg(test)]
    pub(crate) fn forget_settle_holds_for_tests(&self) {
        self.settle_holds.lock().unwrap().clear();
    }

    /// `deposit_swept` 1.1.0 for a `cctp_burn` deposit (`REQ-WH-12`): `parts`
    /// are its minted parts in part order. The top-level `sweep_tx_hash` is
    /// the first part's burn; each entry is a part's mint, with
    /// `sweep_network` and `burn_tx_hash`.
    pub(crate) fn cctp_swept_payload(
        &self,
        id: &str,
        account_id: &str,
        deposit: &Erc20Deposit,
        token_decimals: Option<u8>,
        parts: &[CctpPart],
    ) -> Result<serde_json::Value> {
        let mut entries = Vec::with_capacity(parts.len());
        let mut first_burn: Option<&str> = None;
        for part in parts {
            let (Some(burn), Some(mint)) = (&part.burn, &part.mint) else {
                return Err(anyhow!(
                    "part {} of deposit {} has no burn or no mint recorded",
                    part.part_index,
                    part.deposit_key
                ));
            };
            if part.state != PartState::Minted {
                return Err(anyhow!(
                    "part {} of deposit {} is {}, not minted",
                    part.part_index,
                    part.deposit_key,
                    part.state.as_str()
                ));
            }
            first_burn.get_or_insert(&burn.tx_hash);
            entries.push(serde_json::json!({
                "sweep_network": part.params.destination,
                "burn_tx_hash": burn.tx_hash,
                "sweep_tx_hash": mint.tx_hash,
                "sweep_block_number": mint.block_number,
                "sweep_block_hash": mint.block_hash,
                "sweep_log_index": mint.log_index,
                "sweep_amount": mint.amount,
                "sweep_target": part.params.mint_recipient,
            }));
        }
        let first_burn = first_burn.ok_or_else(|| anyhow!("no minted part"))?;
        Ok(self.token_swept_payload(id, account_id, deposit, token_decimals, first_burn, entries))
    }
}
