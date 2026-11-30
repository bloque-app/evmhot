//! Attestation of the burned parts (amendment 0008 A4, `REQ-SW-18`; F-005
//! T-005-07): once per pass, every `burned` part whose poll is due asks the
//! attestation API for its message, and every `attested` part whose message
//! nears its `expirationBlock` is re-attested.
//!
//! **Schedule.** A part's first poll is 10 minutes after its burn was accepted
//! (`accepted_at`, stored, so a restart keeps it), then one a minute. The
//! next-poll time of a part is in memory only: after a restart a part is
//! simply polled at its next pass if its first-poll time has passed, so no
//! timestamp beyond `accepted_at` needs to survive.
//!
//! **What is recorded.** Only a `complete` message that is the burn's own
//! (`matches_burn`: every field the attester does not assign equals the burn's)
//! is recorded, through `record_cctp_attestation`, and the part becomes
//! `attested`. A `destinationMintTxHash` the answer carries for it is handed
//! to the mint lookup (`sweeper_mint.rs`), which checks that transaction
//! first. A `Malformed` answer, a message that is not the burn's, or a
//! transport or 5xx failure records nothing; the part is polled again later.
//! No alert kind exists in `REQ-OB-4` for these, so they are logged (`warn`,
//! with a repeat every 10th failure of a part) and retried: a `Malformed`
//! answer in 5 minutes, the others on the next minute.
//!
//! **Rate limit.** A 429 pauses every request to that API origin for 5
//! minutes, in the hub shared by all sweepers; this module checks the gate
//! before each request and stops asking while it is closed.
//!
//! **Re-attestation.** An `attested` part whose `expirationBlock` is not 0 and
//! is within 100 destination blocks (or past) gets `POST /v2/reattest/{nonce}`;
//! the answer must be for its nonce. The part's message is then polled once a
//! minute until it differs from the stored one, and the new message,
//! attestation and expiry are recorded as a re-attestation (counted). A
//! refusal is logged and the part keeps its attestation; another request is
//! made no sooner than 10 minutes later. `expirationBlock` 0 is never
//! re-attested. Standard (2000) messages carry 0 on mainnet (T-005-11,
//! plan.md), so this path is for a message that carries an expiry.
//!
//! **For `cctp_unminted`.** What the API last answered about a burned part,
//! and the `delayReason` it gave, are kept with its schedule
//! (`attestation_seen`) and named by the alert (`sweeper_unminted.rs`).

use super::Sweeper;
use crate::attestation::{AttestationError, AttestedMessage, CompleteMessage, MessagesAnswer};
use crate::attestation_client::{
    matches_burn, AttestationHub, FIRST_POLL_DELAY_SECS, POLL_INTERVAL_SECS, REATTEST_MARGIN_BLOCKS,
};
use crate::cctp_abi::MessageV2;
use crate::db::{AttestationRecord, CctpPart, PartState};
use alloy::primitives::{keccak256, B256};
use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use tracing::{debug, info, warn};

/// A malformed or unmatched answer is asked again after this long.
const MALFORMED_RETRY_SECS: u64 = 5 * 60;
/// A re-attestation is asked for again no sooner than this after the last ask.
const REATTEST_RETRY_SECS: u64 = 10 * 60;
/// Every this many failures of one part, the warning is repeated.
const WARN_EVERY: u32 = 10;
/// Requests to one API origin in one pass at most; the rest wait for the next
/// pass, so a slow API cannot hold the network's sweeping for long.
const MAX_REQUESTS_PER_ORIGIN_PER_PASS: u32 = 10;

/// What one pass may still ask of each API origin. After a timeout or a
/// transport error on an origin, the rest of the pass leaves it alone.
#[derive(Default)]
struct PassBudget {
    used: HashMap<String, u32>,
    stopped: HashSet<String>,
}

impl PassBudget {
    fn allows(&self, origin: &str) -> bool {
        !self.stopped.contains(origin)
            && self.used.get(origin).copied().unwrap_or(0) < MAX_REQUESTS_PER_ORIGIN_PER_PASS
    }

    fn spend(&mut self, origin: &str) {
        *self.used.entry(origin.to_string()).or_default() += 1;
    }

    fn stop(&mut self, origin: &str) {
        self.stopped.insert(origin.to_string());
    }

    /// Stops the origin when the failure says it is slow or unreachable.
    fn note(&mut self, origin: &str, e: &AttestationError) {
        if matches!(e, AttestationError::Transport(_)) {
            self.stop(origin);
        }
    }
}

/// An error for a warning: a `Status` is its code only, since its text holds
/// the start of the body (which stays at debug).
fn brief(e: &AttestationError) -> String {
    match e {
        AttestationError::Status(code, _) => format!("the API answered {code}"),
        other => other.to_string(),
    }
}

/// One part's schedule and failures, in memory.
#[derive(Default)]
pub(super) struct PartPoll {
    next_at: u64,
    failures: u32,
    /// What the failures counted were (a new kind starts the count again, so it
    /// is warned about at once).
    failing: &'static str,
    reattest_asked_at: Option<u64>,
    /// A re-attestation was accepted and its new message has not been seen.
    awaiting_reattest: bool,
    /// What the API last said about a burned part, for `cctp_unminted`
    /// (`sweeper_unminted.rs`); none before the first answer.
    seen: Option<String>,
    /// Circle's `delayReason` in the last answer that listed the message.
    delay_reason: Option<String>,
}

impl Sweeper {
    /// The hub (clients, 429 gate, clock) of the attestation API.
    pub fn with_attestation(mut self, hub: Arc<AttestationHub>) -> Self {
        self.attestation = Some(hub);
        self
    }

    /// Unix seconds on the attestation clock (the system's, unless a test moves it).
    pub(super) fn now_secs(&self) -> u64 {
        match &self.attestation {
            Some(h) => h.now(),
            None => crate::attestation_client::Clock::now(&crate::attestation_client::SystemClock),
        }
    }

    /// One pass of attestation work, after the pass's own sweeps. Never fails
    /// the pass: a part's trouble is that part's.
    pub(super) async fn attest_parts(&self) -> Result<()> {
        let Some(hub) = self.attestation.clone() else {
            return Ok(());
        };
        // A plain chain, with no `cctp_burn` target and no part, never reads
        // the store for this and never makes an HTTP call.
        if !self.network_may_have_parts() {
            return Ok(());
        }
        let mut parts = Vec::new();
        for state in [PartState::Burned, PartState::Attested] {
            let chain = self.chain.name.clone();
            parts.extend(
                self.db
                    .blocking(move |db| db.cctp_parts_in_state(&chain, state))
                    .await?,
            );
        }
        let live: HashSet<i64> = parts.iter().map(|p| p.id).collect();
        self.attest_polls
            .lock()
            .unwrap()
            .retain(|id, _| live.contains(id));
        let mut heads: HashMap<String, Option<u64>> = HashMap::new();
        let mut budget = PassBudget::default();
        for part in &parts {
            let result = match part.state {
                PartState::Burned => self.poll_burned(&hub, part, &mut budget).await,
                PartState::Attested => {
                    self.renew_attested(&hub, part, &mut heads, &mut budget)
                        .await
                }
                _ => Ok(()),
            };
            if let Err(e) = result {
                warn!(
                    "[{}] attestation of part {} of deposit {} skipped this pass: {e:#}",
                    self.chain.name, part.part_index, part.deposit_key
                );
            }
        }
        Ok(())
    }

    fn with_poll<T>(&self, id: i64, f: impl FnOnce(&mut PartPoll) -> T) -> T {
        f(self.attest_polls.lock().unwrap().entry(id).or_default())
    }

    /// Notes what the API said about a burned part, for `cctp_unminted`.
    /// `delay` is `Some` only for an answer that listed the message, whose
    /// `delayReason` (or its absence) replaces the one kept.
    fn note_seen(&self, id: i64, status: impl Into<String>, delay: Option<Option<String>>) {
        let status = status.into();
        self.with_poll(id, |p| {
            p.seen = Some(status);
            if let Some(d) = delay {
                p.delay_reason = d;
            }
        });
    }

    /// What the API last said about a burned part, and the `delayReason` it
    /// gave, if any (`cctp_unminted`).
    pub(super) fn attestation_seen(&self, id: i64) -> (Option<String>, Option<String>) {
        self.attest_polls
            .lock()
            .unwrap()
            .get(&id)
            .map_or((None, None), |p| (p.seen.clone(), p.delay_reason.clone()))
    }

    /// Notes a failed request of a part: its next poll, and a warning on the
    /// first failure and every tenth after it.
    fn note_failure(
        &self,
        part: &CctpPart,
        what: &'static str,
        why: &dyn std::fmt::Display,
        full: &dyn std::fmt::Display,
        retry: u64,
    ) {
        let now = self.now_secs();
        let n = self.with_poll(part.id, |p| {
            if p.failing != what {
                p.failing = what;
                p.failures = 0;
            }
            p.failures += 1;
            p.next_at = now + retry;
            p.failures
        });
        if n % WARN_EVERY == 1 {
            warn!(
                "[{}] {what} for part {} of deposit {}: {why}; asking again in {retry}s",
                self.chain.name, part.part_index, part.deposit_key
            );
            debug!("[{}] {what}, in full: {full}", self.chain.name);
        } else {
            debug!(
                "[{}] {what} for part {} of deposit {}: {full}",
                self.chain.name, part.part_index, part.deposit_key
            );
        }
    }

    fn note_rate_limited(&self, hub: &AttestationHub, part: &CctpPart) {
        let until = hub.paused_until(&part.params.attestation_url);
        warn!(
            "[{}] the attestation API answered 429: every request to it pauses until {}",
            self.chain.name,
            until.unwrap_or_default()
        );
    }

    async fn poll_burned(
        &self,
        hub: &AttestationHub,
        part: &CctpPart,
        budget: &mut PassBudget,
    ) -> Result<()> {
        let burn = part
            .burn
            .as_ref()
            .ok_or_else(|| anyhow!("burned part {} has no burn record", part.id))?;
        let now = hub.now();
        let due =
            (burn.accepted_at + FIRST_POLL_DELAY_SECS).max(self.with_poll(part.id, |p| p.next_at));
        let url = &part.params.attestation_url;
        if now < due || hub.paused_until(url).is_some() {
            return Ok(());
        }
        let origin = hub.origin(url);
        if !budget.allows(&origin) {
            return Ok(()); // left for the next pass
        }
        let tx = B256::from_str(&burn.tx_hash)?;
        let burn_message = alloy::primitives::hex::decode(&burn.message)?;
        self.with_poll(part.id, |p| p.next_at = now + POLL_INTERVAL_SECS);
        budget.spend(&origin);
        let answer = hub.messages(url, part.params.source_domain, tx).await;
        if let Err(e) = &answer {
            budget.note(&origin, e);
        }
        match answer {
            Ok(MessagesAnswer::Pending) => {
                self.note_seen(part.id, "not found (404 or an empty list)", Some(None));
                debug!(
                    "[{}] burn {} is not attested yet",
                    self.chain.name, burn.tx_hash
                );
                Ok(())
            }
            Ok(MessagesAnswer::Messages(list)) => {
                let reason = list.iter().find_map(|m| m.delay_reason.clone());
                match select_message(&list, &burn_message, None) {
                    Selected::Found(c, mint) => {
                        self.record(part, c, false).await?;
                        if let Some(tx) = mint {
                            self.note_reported_mint(part, tx);
                        }
                        Ok(())
                    }
                    Selected::Pending => {
                        self.note_seen(part.id, "pending_confirmations", Some(reason.clone()));
                        debug!(
                            "[{}] burn {} awaits confirmations (delay reason {reason:?})",
                            self.chain.name, burn.tx_hash
                        );
                        Ok(())
                    }
                    Selected::Refused(why) => {
                        self.note_seen(
                            part.id,
                            format!("no usable attestation ({why})"),
                            Some(reason),
                        );
                        self.note_failure(
                            part,
                            "no usable attestation",
                            &why,
                            &why,
                            MALFORMED_RETRY_SECS,
                        );
                        Ok(())
                    }
                }
            }
            Err(AttestationError::RateLimited) => {
                self.note_seen(part.id, "rate limited (429)", None);
                self.note_rate_limited(hub, part);
                Ok(())
            }
            Err(AttestationError::Malformed(why)) => {
                self.note_seen(part.id, "malformed answer", None);
                self.note_failure(
                    part,
                    "malformed attestation answer",
                    &why,
                    &why,
                    MALFORMED_RETRY_SECS,
                );
                Ok(())
            }
            Err(e) => {
                self.note_seen(part.id, format!("request failed ({})", brief(&e)), None);
                self.note_failure(
                    part,
                    "attestation request failed",
                    &brief(&e),
                    &e,
                    POLL_INTERVAL_SECS,
                );
                Ok(())
            }
        }
    }

    /// Records a complete message on a part: its first attestation, or a new
    /// one (`record_cctp_attestation` counts the second and later).
    async fn record(&self, part: &CctpPart, c: &CompleteMessage, again: bool) -> Result<()> {
        let rec = AttestationRecord {
            message: c.message.to_string(),
            message_hash: keccak256(&c.message).to_string(),
            nonce: c.nonce.to_string(),
            expiration_block: c.expiration_block.unwrap_or_default(),
            attestation: c.attestation.to_string(),
        };
        let (id, r) = (part.id, rec.clone());
        let recorded = self
            .db
            .blocking(move |db| db.record_cctp_attestation(id, &r))
            .await?;
        // The schedule starts again, but the last ask for a re-attestation is
        // kept: a message still near its expiry must not be asked for twice
        // in a row.
        self.with_poll(part.id, |p| {
            *p = PartPoll {
                reattest_asked_at: p.reattest_asked_at,
                ..PartPoll::default()
            }
        });
        if recorded {
            info!(
                "[{}] part {} of deposit {} is {} (nonce {}, expirationBlock {})",
                self.chain.name,
                part.part_index,
                part.deposit_key,
                if again { "attested again" } else { "attested" },
                rec.nonce,
                rec.expiration_block
            );
        } else {
            warn!(
                "[{}] part {} was not burned or attested when its attestation came",
                self.chain.name, part.id
            );
        }
        Ok(())
    }

    /// An `attested` part: nothing to do unless its message nears its expiry.
    async fn renew_attested(
        &self,
        hub: &AttestationHub,
        part: &CctpPart,
        heads: &mut HashMap<String, Option<u64>>,
        budget: &mut PassBudget,
    ) -> Result<()> {
        let Some(att) = part.attestation.as_ref() else {
            return Ok(());
        };
        // An `expirationBlock` of 0 never expires, so it is never re-attested.
        if att.expiration_block == 0 {
            return Ok(());
        }
        let dest = &part.params.destination;
        if !heads.contains_key(dest) {
            let head = match self.destination_head(dest).await {
                Ok(h) => Some(h),
                Err(e) => {
                    warn!("[{}] destination head unread: {e:#}", self.chain.name);
                    None
                }
            };
            heads.insert(dest.clone(), head);
        }
        let Some(head) = heads[dest] else {
            return Ok(());
        };
        if head.saturating_add(REATTEST_MARGIN_BLOCKS) < att.expiration_block {
            self.attest_polls.lock().unwrap().remove(&part.id);
            return Ok(());
        }
        let url = &part.params.attestation_url;
        let now = hub.now();
        if hub.paused_until(url).is_some() {
            return Ok(());
        }
        let origin = hub.origin(url);
        let nonce = B256::from_str(&att.nonce)?;
        let (asked_at, awaiting, next_at) = self.with_poll(part.id, |p| {
            (p.reattest_asked_at, p.awaiting_reattest, p.next_at)
        });

        if awaiting && now < asked_at.unwrap_or(0) + REATTEST_RETRY_SECS {
            // The request was accepted: look for the new message once a minute.
            if now < next_at || !budget.allows(&origin) {
                return Ok(());
            }
            self.with_poll(part.id, |p| p.next_at = now + POLL_INTERVAL_SECS);
            budget.spend(&origin);
            return self.look_for_renewal(hub, part, nonce, budget).await;
        }
        if asked_at.is_some_and(|t| now < t + REATTEST_RETRY_SECS) {
            return Ok(());
        }

        // Ask (again) for a re-attestation.
        if !budget.allows(&origin) {
            return Ok(());
        }
        budget.spend(&origin);
        self.with_poll(part.id, |p| {
            p.reattest_asked_at = Some(now);
            p.awaiting_reattest = false;
        });
        let asked = hub.reattest(url, nonce).await;
        if let Err(e) = &asked {
            budget.note(&origin, e);
        }
        match asked {
            Ok(r) if r.is_for(nonce) => {
                info!(
                    "[{}] re-attestation requested for part {} of deposit {} (expirationBlock {}, destination head {head})",
                    self.chain.name, part.part_index, part.deposit_key, att.expiration_block
                );
                self.with_poll(part.id, |p| {
                    p.awaiting_reattest = true;
                    p.next_at = now + POLL_INTERVAL_SECS;
                });
            }
            Ok(_) => warn!(
                "[{}] re-attestation of part {} answered for another nonce; the part keeps its attestation",
                self.chain.name, part.part_index
            ),
            Err(AttestationError::RateLimited) => {
                self.note_rate_limited(hub, part);
                // Not a refusal: ask again when the gate opens.
                self.with_poll(part.id, |p| p.reattest_asked_at = None);
            }
            Err(e) => {
                warn!(
                    "[{}] re-attestation of part {} of deposit {} refused or failed ({}); the part keeps its attestation (expirationBlock {}), asking again in {REATTEST_RETRY_SECS}s",
                    self.chain.name,
                    part.part_index,
                    part.deposit_key,
                    brief(&e),
                    att.expiration_block
                );
                debug!("[{}] re-attestation answer in full: {e}", self.chain.name);
            }
        }
        Ok(())
    }

    /// After an accepted re-attestation: reads the part's message again and
    /// records it if it is new.
    async fn look_for_renewal(
        &self,
        hub: &AttestationHub,
        part: &CctpPart,
        nonce: B256,
        budget: &mut PassBudget,
    ) -> Result<()> {
        let (burn, att) = match (&part.burn, &part.attestation) {
            (Some(b), Some(a)) => (b, a),
            _ => return Ok(()),
        };
        let tx = B256::from_str(&burn.tx_hash)?;
        let burn_message = alloy::primitives::hex::decode(&burn.message)?;
        let url = &part.params.attestation_url;
        let answer = hub.messages(url, part.params.source_domain, tx).await;
        if let Err(e) = &answer {
            budget.note(&hub.origin(url), e);
        }
        match answer {
            Ok(MessagesAnswer::Messages(list)) => {
                match select_message(&list, &burn_message, Some(nonce)) {
                    Selected::Found(c, mint) => {
                        if let Some(tx) = mint {
                            self.note_reported_mint(part, tx);
                        }
                        let new = (c.message.to_string(), c.attestation.to_string());
                        let changed = new != (att.message.clone(), att.attestation.clone())
                            || c.expiration_block.unwrap_or_default() != att.expiration_block;
                        if changed && !goes_backwards(att, c) {
                            self.record(part, c, true).await?;
                        } else if changed {
                            warn!(
                                "[{}] part {}: a stale message for the nonce (expirationBlock {:?} against {}) is ignored",
                                self.chain.name,
                                part.part_index,
                                c.expiration_block,
                                att.expiration_block
                            );
                        } else {
                            debug!(
                                "[{}] part {}: the re-attested message is not there yet",
                                self.chain.name, part.part_index
                            );
                        }
                    }
                    Selected::Pending => {}
                    Selected::Refused(why) => {
                        warn!(
                            "[{}] part {}: re-attested message refused: {why}",
                            self.chain.name, part.part_index
                        );
                    }
                }
            }
            Ok(MessagesAnswer::Pending) => {}
            Err(AttestationError::RateLimited) => self.note_rate_limited(hub, part),
            Err(e) => debug!(
                "[{}] part {}: reading the re-attested message failed: {e}",
                self.chain.name, part.part_index
            ),
        }
        Ok(())
    }
}

/// Whether a message would be a step back from the stored one: it expires
/// sooner (0 never expires, the furthest), or was executed at a lower finality.
fn goes_backwards(stored: &AttestationRecord, new: &CompleteMessage) -> bool {
    let reach = |e: u64| if e == 0 { u64::MAX } else { e };
    let finality = alloy::primitives::hex::decode(&stored.message)
        .ok()
        .and_then(|m| MessageV2::decode(&m).ok())
        .map(|m| m.finality_threshold_executed);
    reach(new.expiration_block.unwrap_or_default()) < reach(stored.expiration_block)
        || finality.is_none_or(|f| new.finality_threshold_executed < f)
}

/// What an answer holds for one burn.
enum Selected<'a> {
    /// Exactly one complete message that is the burn's own (and has the nonce
    /// asked for, when one was), with the mint transaction the API reports for
    /// it (`destinationMintTxHash`), if any: the mint lookup checks that first.
    Found(&'a CompleteMessage, Option<B256>),
    /// Messages known but not attested yet, and none usable.
    Pending,
    /// Complete messages that are not the burn's, or are ambiguous: never recorded.
    Refused(String),
}

fn select_message<'a>(
    list: &'a [AttestedMessage],
    burn_message: &[u8],
    nonce: Option<B256>,
) -> Selected<'a> {
    let mut found: Vec<(&CompleteMessage, Option<B256>)> = Vec::new();
    let mut refusals: Vec<String> = Vec::new();
    let mut pending = false;
    for m in list {
        let Some(c) = &m.complete else {
            pending = true;
            continue;
        };
        if nonce.is_some_and(|n| n != c.nonce) {
            continue;
        }
        match matches_burn(burn_message, c) {
            Ok(()) => found.push((c, m.destination_mint_tx_hash)),
            Err(why) => refusals.push(why),
        }
    }
    match found.len() {
        1 => Selected::Found(found[0].0, found[0].1),
        0 if refusals.is_empty() => Selected::Pending,
        0 if pending => Selected::Pending,
        0 => Selected::Refused(format!(
            "no message is the burn's own: {}",
            refusals.join("; ")
        )),
        n => Selected::Refused(format!("{n} messages match the burn")),
    }
}
