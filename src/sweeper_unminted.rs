//! `cctp_unminted` (amendment 0008 A4, `REQ-SW-18`, `REQ-OB-4`; F-005
//! T-005-11): once per pass, after the mint lookup and the settlement, every
//! part in flight on this network (`burned` or `attested`) whose burn was
//! accepted [`UNMINTED_AFTER_SECS`] ago or more and has no passed mint raises
//! `cctp_unminted`, then again every [`UNMINTED_REPEAT_SECS`] while it stays
//! so.
//!
//! **What is in flight.** Only `burned` and `attested` parts
//! (`PartState::in_flight`). A `minted` part has its mint; an `abandoned` one
//! never burned; a `burning` one is not accepted yet, so it has no
//! `accepted_at` to count from; a `landed` one failed the burn check and waits
//! for an operator (INV-5), so it was never a burn in flight.
//!
//! **What the alert names.** The burn transaction (the `tx=` field), the part,
//! the destination, how long ago the burn was accepted, and the attestation
//! status: for a `burned` part, what the API last answered (not asked yet, not
//! found, `pending_confirmations`, rate limited, or a failure) and Circle's
//! `delayReason` when an answer gave one; for an `attested` part, `complete`
//! with its nonce and `expirationBlock`. When the mint lookup found the
//! part's nonce used on the destination but no passing mint (a mint that fails
//! the check, or none found up to the detection height), the alert says that
//! too (T-005-08's two cases).
//!
//! **Clock and memory.** The age counts from the stored `accepted_at` on the
//! attestation clock (`now_secs`), so tests move it. When it was last raised
//! is in memory: after a restart a part still unminted is raised again at the
//! next pass. A part that leaves flight (minted) closes its spell with an
//! info line. A plain network, with no `cctp_burn` target and no part, reads
//! nothing for this.

use super::Sweeper;
use crate::db::{CctpPart, PartState};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use tracing::{error, info};

/// A part in flight this long after its burn was accepted, with no passed
/// mint, raises `cctp_unminted` (`REQ-SW-18`).
pub(crate) const UNMINTED_AFTER_SECS: u64 = 60 * 60;
/// ...then again this often while it stays unminted.
pub(crate) const UNMINTED_REPEAT_SECS: u64 = 60 * 60;

/// The parts `cctp_unminted` was raised for, by part id. In memory.
#[derive(Default)]
pub(super) struct Unminted {
    raised: HashMap<i64, Raised>,
}

struct Raised {
    at: u64,
    deposit_key: String,
    part_index: u64,
}

impl Sweeper {
    /// One pass of the `cctp_unminted` check. A part's trouble is that part's.
    pub(super) async fn raise_unminted(&self) -> Result<()> {
        if !self.network_may_have_parts() {
            return Ok(());
        }
        let mut parts: Vec<CctpPart> = Vec::new();
        for state in [PartState::Burned, PartState::Attested] {
            let chain = self.chain.name.clone();
            parts.extend(
                self.db
                    .blocking(move |db| db.cctp_parts_in_state(&chain, state))
                    .await?,
            );
        }
        let live: HashSet<i64> = parts.iter().map(|p| p.id).collect();
        let closed: Vec<Raised> = {
            let mut m = self.unminted.lock().unwrap();
            let gone: Vec<i64> = m
                .raised
                .keys()
                .filter(|id| !live.contains(id))
                .copied()
                .collect();
            gone.iter().filter_map(|id| m.raised.remove(id)).collect()
        };
        for r in closed {
            info!(
                "[{}] part {} of deposit {} is no longer in flight; cctp_unminted closed",
                self.chain.name, r.part_index, r.deposit_key
            );
        }
        let now = self.now_secs();
        for part in &parts {
            self.note_unminted(part, now);
        }
        Ok(())
    }

    fn note_unminted(&self, part: &CctpPart, now: u64) {
        let Some(burn) = part.burn.as_ref() else {
            return;
        };
        let age = now.saturating_sub(burn.accepted_at);
        if age < UNMINTED_AFTER_SECS {
            return;
        }
        {
            let mut m = self.unminted.lock().unwrap();
            if m.raised
                .get(&part.id)
                .is_some_and(|r| now < r.at + UNMINTED_REPEAT_SECS)
            {
                return;
            }
            m.raised.insert(
                part.id,
                Raised {
                    at: now,
                    deposit_key: part.deposit_key.clone(),
                    part_index: part.part_index,
                },
            );
        }
        error!(
            "EVMHOT_ALERT kind=cctp_unminted network={} deposit={}:{} tx={} part {} ({} {}) has no passed mint on {} {age}s after its burn was accepted; {}",
            part.chain,
            part.chain,
            part.deposit_key,
            burn.tx_hash,
            part.part_index,
            part.state.as_str(),
            part.amount,
            part.params.destination,
            self.unminted_detail(part)
        );
    }

    /// The attestation status, `delayReason` and what the mint lookup found.
    fn unminted_detail(&self, part: &CctpPart) -> String {
        let mut out = match (&part.state, &part.attestation) {
            (PartState::Attested, Some(a)) => format!(
                "attestation complete (nonce {}, expirationBlock {}); delayReason -",
                a.nonce, a.expiration_block
            ),
            _ => {
                let (seen, delay) = self.attestation_seen(part.id);
                format!(
                    "attestation {}; delayReason {}",
                    seen.as_deref().unwrap_or("not asked yet"),
                    delay.as_deref().unwrap_or("-")
                )
            }
        };
        if part.state == PartState::Attested {
            if let Some(problem) = self.mint_problem(part.id) {
                out.push_str("; mint: ");
                out.push_str(&problem);
            }
        }
        out
    }

    /// Test-only: whether `cctp_unminted` is open for a part.
    #[cfg(test)]
    pub(crate) fn unminted_raised(&self, part_id: i64) -> bool {
        self.unminted.lock().unwrap().raised.contains_key(&part_id)
    }
}
