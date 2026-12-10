//! Commanded sweeps of held clients (amendment 0010 A6): `POST /evm/sweep`'s
//! checks, in the order `REQ-CL-8` gives them, and the release they record.

use crate::clients::{held_client, sweep_views, SweepView};
use crate::config::{Config, TargetKind};
use crate::db::{Db, Release, ReleaseInsert};
use alloy::primitives::{Address, U256};
use serde::Serialize;
use std::str::FromStr;

/// Why `POST /evm/sweep` refused (`REQ-CL-8`).
#[derive(Debug, PartialEq, Eq)]
pub enum ReleaseRefusal {
    /// `400`.
    Malformed(String),
    /// `404`.
    NotFound,
    /// `409`.
    Conflict(String),
    /// `422`.
    Unprocessable(String),
}

/// `POST /evm/sweep`'s answer: `202` when `created`, `200` for a retry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReleaseAnswer {
    #[serde(skip)]
    pub created: bool,
    pub operation_id: String,
    pub deposit_id: String,
    pub registration_id: String,
    /// `releasing`, `swept` or `review`.
    pub status: &'static str,
    pub to: String,
    pub amount: String,
    /// Unix seconds.
    pub requested_at: i64,
    pub sweeps: Vec<SweepView>,
}

/// A well-formed `POST /evm/sweep` body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseRequest {
    pub operation_id: String,
    pub registration_id: String,
    pub chain: String,
    /// `{tx_hash}:{log_index}`.
    pub deposit_key: String,
    pub to: Address,
    pub amount: U256,
}

const NOT_HELD: &str = "the deposit is not held: it is in review, failed or swept";
const OPERATION_REUSED: &str = "operation_id was used with another request";
const DEPOSIT_RELEASED: &str = "the deposit already has a release";

/// The `400` checks of `REQ-CL-8`.
pub fn parse_release(body: &[u8]) -> Result<ReleaseRequest, ReleaseRefusal> {
    let bad = |m: &str| ReleaseRefusal::Malformed(m.to_string());
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| bad("the body is not a JSON object"))?;
    if !v.is_object() {
        return Err(bad("the body is not a JSON object"));
    }
    let field = |k: &str| -> Result<String, ReleaseRefusal> {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(str::to_string)
            .ok_or_else(|| ReleaseRefusal::Malformed(format!("{k} must be a string")))
    };
    let operation_id = field("operation_id")?;
    let registration_id = field("registration_id")?;
    let deposit_id = field("deposit_id")?;
    let to = field("to")?;
    let amount = field("amount")?;
    if operation_id.is_empty()
        || operation_id.len() > 128
        || !operation_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
    {
        return Err(bad(
            "operation_id is 1 to 128 characters from [A-Za-z0-9._:-]",
        ));
    }
    // REQ-CL-3: a whole 20-byte address, never a prefix or a suffix.
    let to = (to.len() == 42 && to.starts_with("0x"))
        .then(|| Address::from_str(&to).ok())
        .flatten()
        .ok_or_else(|| bad("to must be a 0x address of 20 bytes"))?;
    if amount.is_empty() || amount.len() > 78 || !amount.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad("amount must be a decimal integer"));
    }
    let amount =
        U256::from_str_radix(&amount, 10).map_err(|_| bad("amount must be a decimal integer"))?;
    let (chain, deposit_key) = deposit_id
        .split_once(':')
        .filter(|(c, k)| !c.is_empty() && k.contains(':'))
        .ok_or_else(|| bad("deposit_id is {chain}:{tx_hash}:{log_index}"))?;
    Ok(ReleaseRequest {
        operation_id,
        registration_id,
        chain: chain.to_string(),
        deposit_key: deposit_key.to_string(),
        to,
        amount,
    })
}

fn answer(db: &Db, release: &Release, created: bool) -> anyhow::Result<ReleaseAnswer> {
    let status = match db
        .get_erc20_deposit_brief(&release.chain, &release.deposit_key)?
        .map(|d| d.status)
        .as_deref()
    {
        Some("swept") => "swept",
        Some("detected") => "releasing",
        _ => "review",
    };
    Ok(ReleaseAnswer {
        created,
        operation_id: release.operation_id.clone(),
        deposit_id: format!("{}:{}", release.chain, release.deposit_key),
        registration_id: release.registration_id.clone(),
        status,
        to: release.to_address.clone(),
        amount: release.amount.clone(),
        requested_at: release.requested_at,
        sweeps: sweep_views(db.get_sweeps(&release.chain, &release.deposit_key)?),
    })
}

/// `REQ-CL-8`: the checks after the signature and the body, in order, then the
/// release recorded in one transaction. `Ok(Err(_))` is a refusal.
pub fn release(
    db: &Db,
    config: &Config,
    client: &str,
    req: &ReleaseRequest,
    now_unix: i64,
) -> anyhow::Result<Result<ReleaseAnswer, ReleaseRefusal>> {
    use ReleaseRefusal::*;
    let candidate = Release {
        client: client.to_string(),
        operation_id: req.operation_id.clone(),
        chain: req.chain.clone(),
        deposit_key: req.deposit_key.clone(),
        registration_id: req.registration_id.clone(),
        to_address: req.to.to_string().to_lowercase(),
        amount: req.amount.to_string(),
        requested_at: now_unix,
    };

    // 404: a recorded token deposit of this registration, which is the client's.
    let (Some(held), Some(chain)) = (held_client(config, client), config.chain(&req.chain)) else {
        return Ok(Err(NotFound));
    };
    let Some(local) = chain.clients.iter().find(|c| c.name == client) else {
        return Ok(Err(NotFound));
    };
    let Some(deposit) = db.get_erc20_deposit_brief(&req.chain, &req.deposit_key)? else {
        return Ok(Err(NotFound));
    };
    if deposit.account_id != req.registration_id
        || !db
            .get_webhook_url(&req.registration_id)?
            .is_some_and(|url| held.url.matches(&url))
    {
        return Ok(Err(NotFound));
    }

    // 409, or 200 for the same request again.
    if let Some(existing) = db.get_release_by_operation(client, &req.operation_id)? {
        return Ok(if existing.same_request(&candidate) {
            Ok(answer(db, &existing, false)?)
        } else {
            Err(Conflict(OPERATION_REUSED.to_string()))
        });
    }
    if db.get_release(&req.chain, &req.deposit_key)?.is_some() {
        return Ok(Err(Conflict(DEPOSIT_RELEASED.to_string())));
    }

    // 422, in order.
    let refuse = |m: &str| Ok(Err(Unprocessable(m.to_string())));
    if deposit.status != "detected" || local.holds_sender(deposit.from_address.as_deref()) {
        return refuse(NOT_HELD);
    }
    if U256::from_str_radix(&deposit.amount, 10).ok() != Some(req.amount) {
        return refuse("amount is not the deposit's amount");
    }
    if !local.allows_destination(&deposit.token_address, &req.to) {
        return refuse(
            "to is not one of the client's destinations for the deposit's network and token",
        );
    }
    // REQ-CL-9: a destination that is a transfer target of the token keeps its bounds.
    let target = chain.target_for_token(&deposit.token_address);
    if target.kind == TargetKind::Transfer
        && target.address.as_deref() == Some(candidate.to_address.as_str())
        && target.min.is_some_and(|min| req.amount < min)
    {
        return refuse("amount is below the destination's minimum");
    }

    Ok(match db.insert_release(&candidate)? {
        ReleaseInsert::Inserted => Ok(answer(db, &candidate, true)?),
        ReleaseInsert::OperationExists(existing) if existing.same_request(&candidate) => {
            Ok(answer(db, &existing, false)?)
        }
        ReleaseInsert::OperationExists(_) => Err(Conflict(OPERATION_REUSED.to_string())),
        ReleaseInsert::DepositReleased => Err(Conflict(DEPOSIT_RELEASED.to_string())),
        ReleaseInsert::NotHeld => Err(Unprocessable(NOT_HELD.to_string())),
    })
}
