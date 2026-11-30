//! Circle's attestation API (Iris V2), as evmhot's code sees it (amendment 0008
//! A4, `REQ-SW-18`): a trait, the answer types, and the pure parsing of the
//! API's JSON. The HTTP client, its timing and its 429 pause are T-005-07; the
//! in-process stub the tests use lives in `fake_cctp.rs`.
//!
//! **Shape of the API**, from Circle's developer documentation as recalled
//! when this was written (the documentation site could not be fetched; marked
//! per field where it matters):
//!
//! - `GET /v2/messages/{sourceDomain}?transactionHash=0x..` answers `200` with
//!   `{"messages": [ { "message", "attestation", "eventNonce", "cctpVersion": 2,
//!   "status": "complete" | "pending_confirmations", "decodedMessage": {...},
//!   "delayReason": null | "..." } ]}`. A message that is not attested yet
//!   carries `"attestation": "PENDING"`. A transaction the API has not indexed
//!   answers `404` (`{"error": ...}`). Whether it answers `404` or an empty
//!   list is one of the plan's unverified points, so both are pending here.
//! - `decodedMessage` carries `sourceDomain`, `destinationDomain`, `nonce`
//!   (the bytes32 the attester assigned), `sender`, `recipient`,
//!   `destinationCaller`, `minFinalityThreshold`, `finalityThresholdExecuted`,
//!   `messageBody` and `decodedMessageBody` (`burnToken`, `mintRecipient`,
//!   `amount`, `messageSender`, `maxFee`, `feeExecuted`, `expirationBlock`,
//!   `hookData`). Numbers are decimal strings.
//! - `delayReason` is a free string (for example `insufficient_fee`,
//!   `amount_above_max`, `insufficient_allowance_available`).
//! - `POST /v2/reattest/{nonce}` answers `200` with
//!   `{"message": "...", "nonce": "0x.."}`; the new attestation and
//!   `expirationBlock` are then read with the `GET` again.
//!
//! **ASSUMED, not in Circle's documentation as far as known:** `mintTxHash`, a
//! message-level field naming the transaction that minted it, which the plan
//! lists as "the API's reported mint transaction". It is parsed when present;
//! whether the real API has any such field is for T-005-11 to settle.

use alloy::primitives::{Bytes, B256};
use async_trait::async_trait;
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

/// A message's status in the API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttestationStatus {
    Complete,
    PendingConfirmations,
    Other(String),
}

/// One entry of the `messages` array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttestedMessage {
    pub status: AttestationStatus,
    pub message: Bytes,
    /// `None` while the API says `PENDING`.
    pub attestation: Option<Bytes>,
    pub event_nonce: Option<String>,
    /// `decodedMessage.nonce`: the V2 nonce, a bytes32 assigned by the attester.
    pub nonce: Option<B256>,
    /// `decodedMessage.decodedMessageBody.expirationBlock`; 0 never expires.
    pub expiration_block: Option<u64>,
    pub delay_reason: Option<String>,
    /// ASSUMED field, see the module comment.
    pub mint_tx_hash: Option<B256>,
}

/// The answer to a message lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessagesAnswer {
    /// A 404 or an empty list: nothing is known about the transaction yet.
    Pending,
    Messages(Vec<AttestedMessage>),
}

/// The answer to a re-attestation request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReattestResponse {
    pub message: String,
    pub nonce: B256,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttestationError {
    /// 429: every request pauses.
    RateLimited,
    /// Any other non-success status.
    Status(u16, String),
    Transport(String),
    Malformed(String),
}

impl fmt::Display for AttestationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited => write!(f, "attestation API rate limited (429)"),
            Self::Status(code, body) => write!(f, "attestation API answered {code}: {body}"),
            Self::Transport(why) => write!(f, "attestation API transport error: {why}"),
            Self::Malformed(why) => write!(f, "attestation API answer malformed: {why}"),
        }
    }
}

impl std::error::Error for AttestationError {}

// async_trait's expansion trips clippy::double_must_use on newer toolchains.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait AttestationApi: Send + Sync {
    /// `GET /v2/messages/{domain}?transactionHash=`.
    async fn messages(
        &self,
        source_domain: u32,
        tx_hash: B256,
    ) -> Result<MessagesAnswer, AttestationError>;

    /// `POST /v2/reattest/{nonce}`.
    async fn reattest(&self, nonce: B256) -> Result<ReattestResponse, AttestationError>;
}

fn malformed(why: impl Into<String>) -> AttestationError {
    AttestationError::Malformed(why.into())
}

fn hex_bytes(v: &Value, what: &str) -> Result<Bytes, AttestationError> {
    let s = v
        .as_str()
        .ok_or_else(|| malformed(format!("{what} missing")))?;
    Bytes::from_str(s).map_err(|e| malformed(format!("{what}: {e}")))
}

fn number(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// Parses a `GET /v2/messages` answer by status and body. 404 and an empty
/// `messages` list are both `Pending`; 429 is `RateLimited`.
pub fn parse_messages_response(
    status: u16,
    body: &str,
) -> Result<MessagesAnswer, AttestationError> {
    match status {
        404 => return Ok(MessagesAnswer::Pending),
        429 => return Err(AttestationError::RateLimited),
        200 => {}
        other => {
            return Err(AttestationError::Status(
                other,
                body.chars().take(200).collect(),
            ))
        }
    }
    let v: Value = serde_json::from_str(body).map_err(|e| malformed(e.to_string()))?;
    let items = v["messages"]
        .as_array()
        .ok_or_else(|| malformed("messages is not a list"))?;
    if items.is_empty() {
        return Ok(MessagesAnswer::Pending);
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let status = match item["status"].as_str() {
            Some("complete") => AttestationStatus::Complete,
            Some("pending_confirmations") => AttestationStatus::PendingConfirmations,
            Some(other) => AttestationStatus::Other(other.to_string()),
            None => return Err(malformed("status missing")),
        };
        let attestation = match item["attestation"].as_str() {
            Some("PENDING") | None => None,
            Some(s) => {
                Some(Bytes::from_str(s).map_err(|e| malformed(format!("attestation: {e}")))?)
            }
        };
        let decoded = &item["decodedMessage"];
        let nonce = decoded["nonce"]
            .as_str()
            .map(|s| B256::from_str(s).map_err(|e| malformed(format!("nonce: {e}"))))
            .transpose()?;
        let mint_tx_hash = item["mintTxHash"]
            .as_str()
            .map(|s| B256::from_str(s).map_err(|e| malformed(format!("mintTxHash: {e}"))))
            .transpose()?;
        out.push(AttestedMessage {
            status,
            message: hex_bytes(&item["message"], "message")?,
            attestation,
            event_nonce: item["eventNonce"].as_str().map(str::to_string),
            nonce,
            expiration_block: number(&decoded["decodedMessageBody"]["expirationBlock"]),
            delay_reason: item["delayReason"].as_str().map(str::to_string),
            mint_tx_hash,
        });
    }
    Ok(MessagesAnswer::Messages(out))
}

/// Parses a `POST /v2/reattest/{nonce}` answer.
pub fn parse_reattest_response(
    status: u16,
    body: &str,
) -> Result<ReattestResponse, AttestationError> {
    match status {
        429 => return Err(AttestationError::RateLimited),
        200 => {}
        other => {
            return Err(AttestationError::Status(
                other,
                body.chars().take(200).collect(),
            ))
        }
    }
    let v: Value = serde_json::from_str(body).map_err(|e| malformed(e.to_string()))?;
    Ok(ReattestResponse {
        message: v["message"].as_str().unwrap_or_default().to_string(),
        nonce: B256::from_str(
            v["nonce"]
                .as_str()
                .ok_or_else(|| malformed("nonce missing"))?,
        )
        .map_err(|e| malformed(format!("nonce: {e}")))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn req_sw_18_a_404_and_an_empty_list_are_both_pending() {
        assert_eq!(
            parse_messages_response(404, r#"{"error":"Message not found"}"#).unwrap(),
            MessagesAnswer::Pending
        );
        assert_eq!(
            parse_messages_response(200, r#"{"messages":[]}"#).unwrap(),
            MessagesAnswer::Pending
        );
    }

    #[test]
    fn req_sw_18_a_429_is_rate_limited_and_other_statuses_are_errors() {
        assert_eq!(
            parse_messages_response(429, "").unwrap_err(),
            AttestationError::RateLimited
        );
        assert!(matches!(
            parse_messages_response(500, "boom").unwrap_err(),
            AttestationError::Status(500, _)
        ));
        assert!(matches!(
            parse_messages_response(200, "not json").unwrap_err(),
            AttestationError::Malformed(_)
        ));
    }

    #[test]
    fn req_sw_18_a_pending_attestation_has_no_bytes() {
        let body = r#"{"messages":[{"message":"0x01","attestation":"PENDING","status":"pending_confirmations","delayReason":"insufficient_fee"}]}"#;
        let MessagesAnswer::Messages(m) = parse_messages_response(200, body).unwrap() else {
            panic!("expected messages");
        };
        assert_eq!(m[0].status, AttestationStatus::PendingConfirmations);
        assert_eq!(m[0].attestation, None);
        assert_eq!(m[0].delay_reason.as_deref(), Some("insufficient_fee"));
    }

    #[test]
    fn req_sw_18_reattest_answer_carries_the_nonce() {
        let n = B256::repeat_byte(7);
        let body = format!(r#"{{"message":"Re-attestation successful","nonce":"{n}"}}"#);
        assert_eq!(parse_reattest_response(200, &body).unwrap().nonce, n);
        assert!(parse_reattest_response(400, "no").is_err());
    }
}
