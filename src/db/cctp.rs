//! What the store keeps for `cctp_burn` targets (amendment 0008, F-005): each
//! deposit's route and sender verdict, the parts in flight, and the relayer's
//! intents. The two backends share these types and their text encodings.

use super::IntentTx;
use anyhow::{bail, Result};

/// Where a deposit of a `cctp_burn` token goes (`REQ-SW-19`). Fixed when the
/// deposit's first sweep is planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// The token's `cctp_burn` target serves the registration.
    CctpBurn,
    /// The registration is not one of its clients: the target's `others`.
    Others,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Route::CctpBurn => "cctp_burn",
            Route::Others => "others",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "cctp_burn" => Ok(Route::CctpBurn),
            "others" => Ok(Route::Others),
            other => bail!("unknown route {other:?}"),
        }
    }
}

/// A stored route. A `cctp_burn` route keeps the canonical snapshot of the
/// target's keys it was planned under (the startup check compares a changed
/// configuration to it); an `others` route has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepositRoute {
    pub route: Route,
    pub target_snapshot: Option<String>,
}

impl DepositRoute {
    pub fn cctp_burn(snapshot: impl Into<String>) -> Self {
        Self {
            route: Route::CctpBurn,
            target_snapshot: Some(snapshot.into()),
        }
    }

    pub fn others() -> Self {
        Self {
            route: Route::Others,
            target_snapshot: None,
        }
    }

    pub(super) fn from_columns(route: &str, snapshot: Option<String>) -> Result<Self> {
        let route = Route::parse(route)?;
        if (route == Route::CctpBurn) != snapshot.is_some() {
            bail!("stored route {route:?} has an inconsistent target snapshot");
        }
        Ok(Self {
            route,
            target_snapshot: snapshot,
        })
    }
}

/// What `fix_deposit_route` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteChange {
    /// No route was stored; this one is now.
    Recorded,
    /// The stored route is the one asked for.
    Unchanged,
    /// A stored `cctp_burn` route with no part ever burned took the new one.
    Replaced { from: DepositRoute },
    /// The stored route differs and stays: it is fixed (`REQ-SW-19`).
    Kept,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteFix {
    /// The route that is stored after the call.
    pub effective: DepositRoute,
    pub change: RouteChange,
}

/// The sender's code, read on two endpoints (`REQ-SW-17`). A failed read or a
/// disagreement has no verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SenderVerdict {
    /// No code on both endpoints: a key controls the address.
    Empty,
    /// An EIP-7702 delegation designator on both.
    Delegation,
    /// Other code on both: the deposit goes to review (`contract_sender`).
    Contract,
}

impl SenderVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            SenderVerdict::Empty => "empty",
            SenderVerdict::Delegation => "delegation",
            SenderVerdict::Contract => "contract",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "empty" => Ok(SenderVerdict::Empty),
            "delegation" => Ok(SenderVerdict::Delegation),
            "contract" => Ok(SenderVerdict::Contract),
            other => bail!("unknown sender verdict {other:?}"),
        }
    }

    /// Whether a burn may go ahead.
    pub fn may_burn(self) -> bool {
        !matches!(self, SenderVerdict::Contract)
    }
}

/// The states of a part (`REQ-SW-16`, `REQ-SW-18`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartState {
    /// The burn intent is recorded, with the destination head, and the burn may
    /// be signed or sent. Not yet accepted.
    Burning,
    /// The burn is accepted: the part is in flight, with no attestation yet.
    Burned,
    /// The message and its attestation are stored.
    Attested,
    /// The mint passed. The part is settled.
    Minted,
    /// The burn never happened (its intent failed or was dropped unsigned).
    Abandoned,
    /// The burn's receipt is a success that fails the burn check: its funds
    /// left the address, but it is not an accepted burn. Committed, never
    /// abandoned automatically; only an operator's resolution may change it
    /// (INV-5).
    Landed,
}

impl PartState {
    pub fn as_str(self) -> &'static str {
        match self {
            PartState::Burning => "burning",
            PartState::Burned => "burned",
            PartState::Attested => "attested",
            PartState::Minted => "minted",
            PartState::Abandoned => "abandoned",
            PartState::Landed => "landed",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "burning" => Ok(PartState::Burning),
            "burned" => Ok(PartState::Burned),
            "attested" => Ok(PartState::Attested),
            "minted" => Ok(PartState::Minted),
            "abandoned" => Ok(PartState::Abandoned),
            "landed" => Ok(PartState::Landed),
            other => bail!("unknown part state {other:?}"),
        }
    }

    /// Accepted and not yet minted: the amount has left the address and is not
    /// yet a recorded sweep.
    pub fn in_flight(self) -> bool {
        matches!(self, PartState::Burned | PartState::Attested)
    }
}

/// What finishing a part needs, copied from its target when the part is
/// planned. Live configuration is never used for these (`REQ-SW-19`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CctpParams {
    pub token_messenger: String,
    pub message_transmitter: String,
    pub destination: String,
    pub destination_token: String,
    pub mint_recipient: String,
    pub source_domain: u32,
    pub destination_domain: u32,
    pub attestation_url: String,
    pub min_finality_threshold: u32,
    /// Decimal, in the token's minor units.
    pub max_fee: String,
}

/// A part, recorded with its burn intent before the burn is signed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewCctpPart {
    /// The source network.
    pub chain: String,
    pub deposit_key: String,
    pub part_index: u64,
    pub amount: String,
    /// The sweep intent that carries the burn.
    pub burn_intent_id: i64,
    /// The destination's head, read before the burn is signed.
    pub dest_head: u64,
    pub params: CctpParams,
}

/// The accepted burn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BurnRecord {
    pub tx_hash: String,
    pub block_number: u64,
    pub block_hash: String,
    /// Unix seconds when the burn was accepted (`cctp_unminted` counts from it).
    pub accepted_at: u64,
    /// `0x` hex of the message the burn's `MessageSent` carried, as the source
    /// network emitted it (nonce and finality executed still zero; the attested
    /// message fills them in).
    pub message: String,
}

/// The attested message. A re-attestation stores a new one for the same part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttestationRecord {
    pub message: String,
    pub message_hash: String,
    pub nonce: String,
    /// 0 never expires.
    pub expiration_block: u64,
    pub attestation: String,
}

/// The passed mint and its coordinate on the destination (`REQ-SW-10`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintRecord {
    pub tx_hash: String,
    pub block_number: u64,
    pub block_hash: String,
    /// Block-level log index of the `Transfer` to the recipient.
    pub log_index: u64,
    pub amount: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CctpPart {
    pub id: i64,
    pub chain: String,
    pub deposit_key: String,
    pub part_index: u64,
    pub amount: String,
    pub state: PartState,
    pub burn_intent_id: i64,
    pub dest_head: u64,
    pub params: CctpParams,
    pub burn: Option<BurnRecord>,
    pub attestation: Option<AttestationRecord>,
    /// How many times the message was attested again after the first.
    pub reattestations: u64,
    pub mint: Option<MintRecord>,
}

/// What is stored before a relay is signed (`REQ-SW-18`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRelayIntent {
    /// The destination network, where the relayer signs.
    pub chain: String,
    pub part_id: i64,
    pub relayer: String,
}

/// A relay of one part's message. Follows `REQ-SW-13`: the part never changes,
/// and a destination has at most one open (`pending`) intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayIntent {
    pub id: i64,
    pub chain: String,
    pub part_id: i64,
    pub relayer: String,
    pub state: String,
    pub txs: Vec<IntentTx>,
    pub tx_hash: Option<String>,
    pub nonce: Option<u64>,
    pub raw_tx: Option<String>,
    pub passes: u64,
    pub gone_block: u64,
}

/// A deposit routed to a `cctp_burn` target that is unsettled and committed:
/// it has a part in flight, burning or burned, or it is part-swept with parts
/// still owed (`REQ-SW-19`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedDeposit {
    pub chain: String,
    pub deposit_key: String,
    pub token_address: String,
    /// The canonical snapshot of the target keys the deposit was planned under.
    pub target_snapshot: String,
}

/// The states an intent may be finished in.
pub(super) const RELAY_FINAL_STATES: &[&str] = &[
    "succeeded",
    "failed",
    "dropped",
    "review",
    "review_gone",
    "closed_by_operator",
];

/// Part states that count as committed: money may have left, or has left, the
/// address.
pub(super) const COMMITTING_PART_STATES: &str =
    "'burning', 'burned', 'attested', 'minted', 'landed'";
