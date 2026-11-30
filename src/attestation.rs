//! Circle's attestation API (Iris V2), as evmhot's code sees it (amendment 0008
//! A4, `REQ-SW-18`): a trait, the answer types, and the pure parsing of the
//! API's JSON. The HTTP client, its timing and its 429 pause are T-005-07; the
//! in-process stub the tests use lives in `fake_cctp.rs`.
//!
//! **Shape of the API, VERIFIED on 30 Nov 2026 against Circle's API reference**
//! (`developers.circle.com/api-reference/cctp/all/get-messages-v2` and
//! `.../reattest-message`):
//!
//! - `GET /v2/messages/{sourceDomainId}?transactionHash=0x..` answers `200` with
//!   `{"sourceTxHash", "messages": [ {...} ]}`. Each message has `message`
//!   (`"0x"` while the attestation is not available), `attestation`
//!   (`"PENDING"` while it is not), `eventNonce`, `cctpVersion` (1 or 2),
//!   `status` (`complete` or `pending_confirmations`), `delayReason` (null or
//!   `insufficient_fee`, `amount_above_max`, `insufficient_allowance_available`),
//!   `decodedMessage` (nullable: `sourceDomain`, `destinationDomain`, `nonce`,
//!   `sender`, `recipient`, `destinationCaller`, `minFinalityThreshold`,
//!   `finalityThresholdExecuted`, `messageBody`, `decodedMessageBody` with
//!   `burnToken`, `mintRecipient`, `amount`, `messageSender`, `maxFee`,
//!   `feeExecuted`, `expirationBlock`, `hookData`; numbers are strings), and,
//!   for forwarded messages, `forwardState`, `forwardTxHash` and
//!   `destinationMintTxHash` ("mint transaction hash observed on the
//!   destination chain").
//! - The documented errors are `400 {"code": 400, "message": "Bad request."}`
//!   and `404 {"code": 404, "message": "Not found."}`. No 429 is documented.
//! - `POST /v2/reattest/{nonce}` "re-attests a pre-finality CCTP message" as
//!   finalized; no request body; `200` answers `{"message": "Re-attestation
//!   successfully requested for nonce.", "nonce": "234"}`, which only confirms
//!   the request (the example nonce is decimal). The new attestation is read
//!   with the `GET` again. Eligibility is not documented beyond "pre-finality".
//!
//! **Seen on the real API, 30 Nov 2026** (T-005-11, plan.md): a transaction
//! it has not indexed answers `404` with `{"error": "Message not found for
//! provided parameters"}` (any 404 is read as pending, whatever its body; an
//! empty list is too, though it was not seen). A standard (2000) message's
//! `expirationBlock` is `"0"`, so it never expires and is never re-attested
//! here. `destinationMintTxHash` is also given for a message that was not
//! forwarded. A `decodedCctpXMessageBody` field (null) is ignored.
//! **UNVERIFIED:** how a 429 looks.
//!
//! **Fail-safe.** A pending answer carries no message, no nonce and no decoded
//! field: `usedNonces[0]` is set at initialisation, so a relayer that took a
//! pending message's zero nonce would believe it already minted. An answer
//! that contradicts itself or the request is `Malformed`, never guessed at.

use alloy::primitives::{Bytes, B256, U256};

use crate::cctp_abi::{BurnMessageV2, MessageV2};
use async_trait::async_trait;
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

/// A message's status in the API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttestationStatus {
    Complete,
    PendingConfirmations,
}

/// What a `complete` message carries. Only a complete message has any of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompleteMessage {
    pub message: Bytes,
    pub attestation: Bytes,
    /// The V2 nonce, a bytes32 assigned by the attester. Never zero.
    pub nonce: B256,
    /// The burn body's `expirationBlock`: `Some(0)` never expires; `None` when
    /// the answer does not say.
    pub expiration_block: Option<u64>,
    pub finality_threshold_executed: u32,
}

/// One entry of the `messages` array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttestedMessage {
    pub status: AttestationStatus,
    pub event_nonce: Option<String>,
    pub delay_reason: Option<String>,
    /// `destinationMintTxHash`, when the message is complete and reports it.
    pub destination_mint_tx_hash: Option<B256>,
    /// `Some` only when the status is `complete`.
    pub complete: Option<CompleteMessage>,
}

/// The answer to a message lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessagesAnswer {
    /// A 404 or an empty list: nothing is known about the transaction yet.
    Pending,
    Messages(Vec<AttestedMessage>),
}

/// The answer to a re-attestation request: it only confirms the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReattestResponse {
    pub message: String,
    /// Parsed from a decimal or a hex string.
    pub nonce: B256,
}

impl ReattestResponse {
    /// Whether the answer is about the nonce that was asked for.
    pub fn is_for(&self, asked: B256) -> bool {
        self.nonce == asked
    }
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

fn number(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

/// A nonce as the API writes it: `0x` hex, or decimal.
pub fn parse_nonce(s: &str) -> Result<B256, AttestationError> {
    let v = match s.strip_prefix("0x") {
        Some(h) => U256::from_str_radix(h, 16),
        None => U256::from_str_radix(s, 10),
    }
    .map_err(|e| malformed(format!("nonce {s:?}: {e}")))?;
    Ok(B256::from(v.to_be_bytes::<32>()))
}

fn is_unavailable(s: Option<&str>) -> bool {
    matches!(s, None | Some("") | Some("0x") | Some("PENDING"))
}

fn parse_one(item: &Value, source_domain: u32) -> Result<AttestedMessage, AttestationError> {
    if let Some(v) = item.get("cctpVersion").filter(|v| !v.is_null()) {
        if number(v) != Some(2) {
            return Err(malformed(format!("cctpVersion {v} is not 2")));
        }
    }
    let status = match item["status"].as_str() {
        Some("complete") => AttestationStatus::Complete,
        Some("pending_confirmations") => AttestationStatus::PendingConfirmations,
        Some(other) => return Err(malformed(format!("unknown status {other:?}"))),
        None => return Err(malformed("status missing")),
    };
    let event_nonce = item["eventNonce"].as_str().map(str::to_string);
    let delay_reason = item["delayReason"].as_str().map(str::to_string);
    let attestation = item["attestation"].as_str();

    if status == AttestationStatus::PendingConfirmations {
        // Not attested: only the placeholder is acceptable, and nothing else is read.
        if !is_unavailable(attestation) {
            return Err(malformed("pending_confirmations with a real attestation"));
        }
        return Ok(AttestedMessage {
            status,
            event_nonce,
            delay_reason,
            destination_mint_tx_hash: None,
            complete: None,
        });
    }

    if is_unavailable(attestation) {
        return Err(malformed("complete without an attestation"));
    }
    if is_unavailable(item["message"].as_str()) {
        return Err(malformed("complete without a message"));
    }
    let attestation = Bytes::from_str(attestation.unwrap_or_default())
        .map_err(|e| malformed(format!("attestation: {e}")))?;
    let message = Bytes::from_str(item["message"].as_str().unwrap_or_default())
        .map_err(|e| malformed(format!("message: {e}")))?;
    if attestation.is_empty() || message.is_empty() {
        return Err(malformed("complete with an empty attestation or message"));
    }
    let m = MessageV2::decode(&message).map_err(malformed)?;
    if m.source_domain != source_domain {
        return Err(malformed(format!(
            "message is from domain {}, asked for {source_domain}",
            m.source_domain
        )));
    }
    if m.nonce.is_zero() {
        return Err(malformed("complete with a zero nonce"));
    }
    let burn = BurnMessageV2::decode(&m.body).ok();
    let mut expiration_block = match &burn {
        Some(b) => Some(
            u64::try_from(b.expiration_block)
                .map_err(|_| malformed("expirationBlock does not fit 64 bits"))?,
        ),
        None => None,
    };

    // The decoded copy, when there is one, must agree with the message itself.
    let decoded = &item["decodedMessage"];
    if !decoded.is_null() {
        if let Some(n) = decoded["nonce"].as_str() {
            if parse_nonce(n)? != m.nonce {
                return Err(malformed("decodedMessage.nonce differs from the message"));
            }
        }
        if let Some(d) = decoded.get("sourceDomain").filter(|d| !d.is_null()) {
            if number(d) != Some(u64::from(source_domain)) {
                return Err(malformed(format!(
                    "decodedMessage.sourceDomain {d} is not {source_domain}"
                )));
            }
        }
        if let Some(e) = decoded["decodedMessageBody"]
            .get("expirationBlock")
            .filter(|e| !e.is_null())
        {
            let n =
                number(e).ok_or_else(|| malformed(format!("expirationBlock {e} unparseable")))?;
            if expiration_block.is_some_and(|b| b != n) {
                return Err(malformed("expirationBlock differs from the message"));
            }
            expiration_block = Some(n);
        }
    }

    let destination_mint_tx_hash = item["destinationMintTxHash"]
        .as_str()
        .map(|s| B256::from_str(s).map_err(|e| malformed(format!("destinationMintTxHash: {e}"))))
        .transpose()?;
    Ok(AttestedMessage {
        status,
        event_nonce,
        delay_reason,
        destination_mint_tx_hash,
        complete: Some(CompleteMessage {
            message,
            attestation,
            nonce: m.nonce,
            expiration_block,
            finality_threshold_executed: m.finality_threshold_executed,
        }),
    })
}

/// Parses a `GET /v2/messages/{source_domain}?transactionHash={tx_hash}`
/// answer by status and body. 404 and an empty `messages` list are both
/// `Pending`; 429 is `RateLimited`. Whatever the answer says about its source
/// domain or transaction must match the request.
pub fn parse_messages_response(
    status: u16,
    body: &str,
    source_domain: u32,
    tx_hash: B256,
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
    if let Some(t) = v.get("sourceTxHash").filter(|t| !t.is_null()) {
        let t = t
            .as_str()
            .ok_or_else(|| malformed("sourceTxHash is not a string"))?;
        if B256::from_str(t).map_err(|e| malformed(format!("sourceTxHash: {e}")))? != tx_hash {
            return Err(malformed("sourceTxHash is not the transaction asked for"));
        }
    }
    let items = v["messages"]
        .as_array()
        .ok_or_else(|| malformed("messages is not a list"))?;
    if items.is_empty() {
        return Ok(MessagesAnswer::Pending);
    }
    items
        .iter()
        .map(|i| parse_one(i, source_domain))
        .collect::<Result<Vec<_>, _>>()
        .map(MessagesAnswer::Messages)
}

/// Parses a `POST /v2/reattest/{nonce}` answer. The caller checks
/// `is_for(asked)`.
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
        nonce: parse_nonce(
            v["nonce"]
                .as_str()
                .ok_or_else(|| malformed("nonce missing"))?,
        )?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cctp_abi::{BurnMessageV2, MessageV2};
    use serde_json::json;

    const TX: B256 = B256::repeat_byte(0xab);

    fn message_bytes(source_domain: u32, nonce: B256, expiration: u64) -> Bytes {
        let body = BurnMessageV2 {
            version: 1,
            burn_token: B256::repeat_byte(1),
            mint_recipient: B256::repeat_byte(2),
            amount: U256::from(5u8),
            message_sender: B256::repeat_byte(3),
            max_fee: U256::ZERO,
            fee_executed: U256::ZERO,
            expiration_block: U256::from(expiration),
            hook_data: Bytes::new(),
        }
        .encode();
        Bytes::from(
            MessageV2 {
                version: 1,
                source_domain,
                destination_domain: 7,
                nonce,
                sender: B256::repeat_byte(4),
                recipient: B256::repeat_byte(5),
                destination_caller: B256::ZERO,
                min_finality_threshold: 2000,
                finality_threshold_executed: 2000,
                body: Bytes::from(body),
            }
            .encode(),
        )
    }

    fn nonce() -> B256 {
        B256::repeat_byte(0x11)
    }

    fn complete_item() -> Value {
        let m = message_bytes(6, nonce(), 0);
        json!({
            "message": m.to_string(),
            "attestation": "0xdeadbeef",
            "eventNonce": "9682",
            "cctpVersion": 2,
            "status": "complete",
            "delayReason": null,
            "decodedMessage": {
                "sourceDomain": "6",
                "nonce": nonce().to_string(),
                "decodedMessageBody": {"expirationBlock": "0"}
            }
        })
    }

    fn body(item: Value) -> String {
        json!({"sourceTxHash": TX.to_string(), "messages": [item]}).to_string()
    }

    fn parse(item: Value) -> Result<MessagesAnswer, AttestationError> {
        parse_messages_response(200, &body(item), 6, TX)
    }

    fn with(mut item: Value, k: &str, v: Value) -> Value {
        item[k] = v;
        item
    }

    fn is_malformed(r: Result<MessagesAnswer, AttestationError>) -> bool {
        matches!(r, Err(AttestationError::Malformed(_)))
    }

    #[test]
    fn req_sw_18_a_404_and_an_empty_list_are_both_pending() {
        assert_eq!(
            parse_messages_response(404, r#"{"code":404,"message":"Not found."}"#, 6, TX).unwrap(),
            MessagesAnswer::Pending
        );
        // What the real API answered for an unindexed transaction (T-005-11).
        assert_eq!(
            parse_messages_response(
                404,
                r#"{"error":"Message not found for provided parameters"}"#,
                6,
                TX
            )
            .unwrap(),
            MessagesAnswer::Pending
        );
        assert_eq!(
            parse_messages_response(200, r#"{"messages":[]}"#, 6, TX).unwrap(),
            MessagesAnswer::Pending
        );
    }

    #[test]
    fn req_sw_18_a_429_is_rate_limited_and_other_statuses_are_errors() {
        assert_eq!(
            parse_messages_response(429, "", 6, TX).unwrap_err(),
            AttestationError::RateLimited
        );
        assert!(matches!(
            parse_messages_response(500, "boom", 6, TX).unwrap_err(),
            AttestationError::Status(500, _)
        ));
        assert!(matches!(
            parse_messages_response(400, r#"{"code":400,"message":"Bad request."}"#, 6, TX)
                .unwrap_err(),
            AttestationError::Status(400, _)
        ));
        assert!(is_malformed(parse_messages_response(
            200, "not json", 6, TX
        )));
    }

    #[test]
    fn req_sw_18_a_complete_message_reads_its_nonce_and_expiry() {
        let MessagesAnswer::Messages(m) = parse(complete_item()).unwrap() else {
            panic!("messages");
        };
        let c = m[0].complete.as_ref().unwrap();
        assert_eq!(c.nonce, nonce());
        assert_eq!(c.expiration_block, Some(0), "0 is no expiry, not absent");
        assert_eq!(c.finality_threshold_executed, 2000);
        assert_eq!(m[0].event_nonce.as_deref(), Some("9682"));
    }

    #[test]
    fn req_sw_18_a_pending_message_has_no_message_no_nonce_and_no_decoded_fields() {
        // What Circle sends while the attestation is unavailable, plus a decoded
        // body the parser must not read from.
        let item = json!({
            "message": "0x", "attestation": "PENDING", "eventNonce": "9682",
            "cctpVersion": 2, "status": "pending_confirmations",
            "delayReason": "insufficient_fee",
            "decodedMessage": {"nonce": "0", "sourceDomain": "6"}
        });
        let MessagesAnswer::Messages(m) = parse(item).unwrap() else {
            panic!("messages");
        };
        assert_eq!(m[0].status, AttestationStatus::PendingConfirmations);
        assert_eq!(m[0].complete, None, "no nonce: usedNonces(0) reads as used");
        assert_eq!(m[0].delay_reason.as_deref(), Some("insufficient_fee"));
        assert_eq!(m[0].destination_mint_tx_hash, None);
        // A null attestation is the same placeholder.
        let item = json!({"message": "0x", "attestation": null, "status": "pending_confirmations"});
        assert!(parse(item).is_ok());
    }

    #[test]
    fn req_sw_18_a_complete_message_without_a_real_attestation_or_message_is_malformed() {
        let base = complete_item();
        for att in [json!("PENDING"), json!("0x"), json!(""), json!(null)] {
            assert!(
                is_malformed(parse(with(base.clone(), "attestation", att.clone()))),
                "attestation {att}"
            );
        }
        let mut no_att = base.clone();
        no_att.as_object_mut().unwrap().remove("attestation");
        assert!(is_malformed(parse(no_att)));
        for msg in [json!("0x"), json!(""), json!(null)] {
            assert!(
                is_malformed(parse(with(base.clone(), "message", msg.clone()))),
                "message {msg}"
            );
        }
        let mut no_msg = base.clone();
        no_msg.as_object_mut().unwrap().remove("message");
        assert!(is_malformed(parse(no_msg)));
        // A message too short to be one.
        assert!(is_malformed(parse(with(base, "message", json!("0x0102")))));
    }

    #[test]
    fn req_sw_18_a_pending_message_with_a_real_attestation_is_malformed() {
        let item = with(complete_item(), "status", json!("pending_confirmations"));
        assert!(is_malformed(parse(item)));
    }

    #[test]
    fn req_sw_18_an_unknown_status_or_a_non_v2_message_is_malformed() {
        assert!(is_malformed(parse(with(
            complete_item(),
            "status",
            json!("failed")
        ))));
        let mut no_status = complete_item();
        no_status.as_object_mut().unwrap().remove("status");
        assert!(is_malformed(parse(no_status)));
        assert!(is_malformed(parse(with(
            complete_item(),
            "cctpVersion",
            json!(1)
        ))));
        // Absent is fine; so is a numeric 2 or a null.
        let mut absent = complete_item();
        absent.as_object_mut().unwrap().remove("cctpVersion");
        assert!(parse(absent).is_ok());
        assert!(parse(with(complete_item(), "cctpVersion", json!(null))).is_ok());
    }

    #[test]
    fn req_sw_18_an_unparseable_expiration_block_is_malformed_and_zero_is_not_absent() {
        let mut item = complete_item();
        item["decodedMessage"]["decodedMessageBody"]["expirationBlock"] = json!("soon");
        assert!(is_malformed(parse(item)));
        // Disagreeing with the message bytes.
        let mut item = complete_item();
        item["decodedMessage"]["decodedMessageBody"]["expirationBlock"] = json!("99");
        assert!(is_malformed(parse(item)));
        // Absent from the decoded copy: read from the message bytes.
        let mut item = complete_item();
        item["decodedMessage"] = json!(null);
        let MessagesAnswer::Messages(m) = parse(item).unwrap() else {
            panic!("messages");
        };
        assert_eq!(m[0].complete.as_ref().unwrap().expiration_block, Some(0));
        // A real expiry.
        let msg = message_bytes(6, nonce(), 4242);
        let item = json!({"message": msg.to_string(), "attestation": "0x01", "status": "complete"});
        let MessagesAnswer::Messages(m) = parse(item).unwrap() else {
            panic!("messages");
        };
        assert_eq!(m[0].complete.as_ref().unwrap().expiration_block, Some(4242));
    }

    #[test]
    fn req_sw_18_an_answer_for_another_domain_or_transaction_is_malformed() {
        // sourceTxHash at the top.
        let other = json!({"sourceTxHash": B256::repeat_byte(1).to_string(),
                           "messages": [complete_item()]})
        .to_string();
        assert!(is_malformed(parse_messages_response(200, &other, 6, TX)));
        // Absent is fine.
        let none = json!({"messages": [complete_item()]}).to_string();
        assert!(parse_messages_response(200, &none, 6, TX).is_ok());
        // The decoded source domain.
        let mut item = complete_item();
        item["decodedMessage"]["sourceDomain"] = json!("7");
        assert!(is_malformed(parse(item)));
        // The message's own source domain.
        let msg = message_bytes(7, nonce(), 0);
        let item = json!({"message": msg.to_string(), "attestation": "0x01", "status": "complete"});
        assert!(is_malformed(parse(item)));
        // The requested domain is what is compared.
        assert!(is_malformed(parse_messages_response(
            200,
            &body(complete_item()),
            7,
            TX
        )));
    }

    #[test]
    fn req_sw_18_a_zero_or_disagreeing_nonce_is_malformed() {
        let msg = message_bytes(6, B256::ZERO, 0);
        let item = json!({"message": msg.to_string(), "attestation": "0x01", "status": "complete"});
        assert!(is_malformed(parse(item)));
        let mut item = complete_item();
        item["decodedMessage"]["nonce"] = json!(B256::repeat_byte(0x22).to_string());
        assert!(is_malformed(parse(item)));
        // A decimal decoded nonce that equals the message's is accepted.
        let msg = message_bytes(6, B256::from(U256::from(9682u64).to_be_bytes::<32>()), 0);
        let item = json!({"message": msg.to_string(), "attestation": "0x01", "status": "complete",
                          "decodedMessage": {"nonce": "9682"}});
        assert!(parse(item).is_ok());
    }

    #[test]
    fn req_sw_18_the_destination_mint_transaction_is_read_when_reported() {
        let mint = B256::repeat_byte(0x33);
        let item = with(
            complete_item(),
            "destinationMintTxHash",
            json!(mint.to_string()),
        );
        let MessagesAnswer::Messages(m) = parse(item).unwrap() else {
            panic!("messages");
        };
        assert_eq!(m[0].destination_mint_tx_hash, Some(mint));
        assert!(is_malformed(parse(with(
            complete_item(),
            "destinationMintTxHash",
            json!("nope")
        ))));
    }

    #[test]
    fn req_sw_18_reattest_answer_nonce_may_be_decimal_or_hex() {
        let n = B256::from(U256::from(234u64).to_be_bytes::<32>());
        let r = parse_reattest_response(
            200,
            r#"{"message":"Re-attestation successfully requested for nonce.","nonce":"234"}"#,
        )
        .unwrap();
        assert_eq!(r.nonce, n);
        assert!(r.is_for(n));
        assert!(!r.is_for(B256::repeat_byte(1)));
        let h = B256::repeat_byte(7);
        let body = format!(r#"{{"message":"ok","nonce":"{h}"}}"#);
        assert_eq!(parse_reattest_response(200, &body).unwrap().nonce, h);
        assert!(matches!(
            parse_reattest_response(400, r#"{"code":400,"message":"Bad request."}"#).unwrap_err(),
            AttestationError::Status(400, _)
        ));
        assert!(matches!(
            parse_reattest_response(200, r#"{"message":"ok","nonce":"zz"}"#).unwrap_err(),
            AttestationError::Malformed(_)
        ));
    }
}
