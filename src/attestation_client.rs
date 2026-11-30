//! The attestation client (F-005 T-005-07, amendment 0008 A4, `REQ-SW-18`):
//! the HTTP transport to Circle's Iris V2 API, the shared rate-limit gate, the
//! clock the schedule reads, and the pure check that an attested message is
//! the one a burn emitted.
//!
//! - **`IrisClient`** implements `AttestationApi` over reqwest: `GET
//!   {base}/v2/messages/{domain}?transactionHash=` and `POST
//!   {base}/v2/reattest/{nonce}`. Iris needs no API key. Timeouts are bounded
//!   (5 s to connect, 20 s in all), and the status and body go to the pure
//!   parsers of `attestation.rs`. A body is never logged at info level; at
//!   debug only its length and status.
//! - **`AttestationHub`** owns one client per attestation origin and one
//!   rate-limit gate per origin, shared by every sweeper that holds the hub: a
//!   429 on any request (a `GET` or a `POST`) pauses every request to that
//!   origin for 5 minutes. The gate is separate from the RPC pool's backoff. A
//!   transport error, a 5xx and a malformed answer pause nothing: the caller
//!   tries again on its next poll.
//! - **`Clock`** is the one time source of the schedule (and of a burn's
//!   `accepted_at`), so tests move time without sleeping.

use crate::attestation::{
    parse_messages_response, parse_reattest_response, AttestationApi, AttestationError,
    CompleteMessage, MessagesAnswer, ReattestResponse,
};
use crate::cctp_abi::{BurnMessageV2, MessageV2};
use alloy::primitives::B256;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::debug;

/// The first poll comes this long after the burn was accepted (`REQ-SW-18`).
pub const FIRST_POLL_DELAY_SECS: u64 = 10 * 60;
/// After the first poll, one a minute.
pub const POLL_INTERVAL_SECS: u64 = 60;
/// A 429 pauses every request to the API for this long.
pub const RATE_LIMIT_PAUSE_SECS: u64 = 5 * 60;
/// A re-attestation is asked for when the message expires within this many
/// destination blocks (`REQ-SW-18`), or has expired.
pub const REATTEST_MARGIN_BLOCKS: u64 = 100;
/// The largest answer body read; a bigger one is a transport error.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Unix seconds.
pub trait Clock: Send + Sync {
    fn now(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }
}

/// A clock a test moves by hand.
#[cfg(test)]
pub struct ManualClock(std::sync::atomic::AtomicU64);

#[cfg(test)]
impl ManualClock {
    pub fn new(start: u64) -> Arc<Self> {
        Arc::new(Self(std::sync::atomic::AtomicU64::new(start)))
    }

    pub fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
impl Clock for ManualClock {
    fn now(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Circle's attestation API over HTTP.
pub struct IrisClient {
    base: String,
    http: reqwest::Client,
}

impl IrisClient {
    /// `base` is the configured `attestation_url` (no trailing slash).
    pub fn new(base: &str) -> Result<Self, AttestationError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| AttestationError::Transport(e.to_string()))?;
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            http,
        })
    }

    async fn finish(
        &self,
        what: &str,
        sent: Result<reqwest::Response, reqwest::Error>,
    ) -> Result<(u16, String), AttestationError> {
        let resp = sent.map_err(|e| AttestationError::Transport(e.without_url().to_string()))?;
        let status = resp.status().as_u16();
        let too_large =
            || AttestationError::Transport(format!("answer larger than {MAX_BODY_BYTES} bytes"));
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_BODY_BYTES as u64)
        {
            return Err(too_large());
        }
        let mut raw: Vec<u8> = Vec::new();
        let mut resp = resp;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| AttestationError::Transport(e.without_url().to_string()))?
        {
            if raw.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(too_large());
            }
            raw.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&raw).into_owned();
        debug!("attestation API {what}: {status}, {} bytes", body.len());
        Ok((status, body))
    }
}

#[async_trait]
impl AttestationApi for IrisClient {
    async fn messages(
        &self,
        source_domain: u32,
        tx_hash: B256,
    ) -> Result<MessagesAnswer, AttestationError> {
        let url = format!("{}/v2/messages/{source_domain}", self.base);
        let sent = self
            .http
            .get(url)
            .query(&[("transactionHash", tx_hash.to_string())])
            .send()
            .await;
        let (status, body) = self.finish("GET messages", sent).await?;
        parse_messages_response(status, &body, source_domain, tx_hash)
    }

    async fn reattest(&self, nonce: B256) -> Result<ReattestResponse, AttestationError> {
        let url = format!("{}/v2/reattest/{nonce}", self.base);
        let sent = self.http.post(url).send().await;
        let (status, body) = self.finish("POST reattest", sent).await?;
        let r = parse_reattest_response(status, &body)?;
        if !r.is_for(nonce) {
            return Err(AttestationError::Malformed(
                "re-attestation answered for another nonce".into(),
            ));
        }
        Ok(r)
    }
}

type ApiFactory = dyn Fn(&str) -> Result<Arc<dyn AttestationApi>, AttestationError> + Send + Sync;

/// The clients and the rate-limit gates of every attestation origin in use,
/// shared by the sweepers of all networks.
pub struct AttestationHub {
    clock: Arc<dyn Clock>,
    make: Box<ApiFactory>,
    apis: Mutex<HashMap<String, Arc<dyn AttestationApi>>>,
    /// Origin to the unix second its requests may resume.
    paused_until: Mutex<HashMap<String, u64>>,
}

/// The gate's key: scheme, host and port, so two URLs of one API share a gate.
fn origin_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => {
            format!(
                "{}://{}",
                u.scheme(),
                u.host_str().unwrap_or_default().to_lowercase()
            ) + &u.port().map(|p| format!(":{p}")).unwrap_or_default()
        }
        Err(_) => url.to_string(),
    }
}

/// The key of a client: the base URL, normalized (scheme and host lowercased,
/// no query, fragment or trailing slash), so two path prefixes on one host
/// are two clients.
fn base_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => format!("{}{}", origin_of(url), u.path().trim_end_matches('/')),
        Err(_) => url.trim_end_matches('/').to_string(),
    }
}

impl AttestationHub {
    /// The key of the 429 gate and of a pass's request budget: the origin.
    pub fn origin(&self, url: &str) -> String {
        origin_of(url)
    }

    /// The real client, on the system clock.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            clock: Arc::new(SystemClock),
            make: Box::new(|url| Ok(Arc::new(IrisClient::new(url)?) as Arc<dyn AttestationApi>)),
            apis: Mutex::new(HashMap::new()),
            paused_until: Mutex::new(HashMap::new()),
        })
    }

    /// One API answering for every URL, on a given clock. For tests.
    #[cfg(test)]
    pub fn with_api(api: Arc<dyn AttestationApi>, clock: Arc<dyn Clock>) -> Arc<Self> {
        Self::with_factory(Box::new(move |_| Ok(api.clone())), clock)
    }

    /// A client made by `make` for each base URL. For tests.
    #[cfg(test)]
    pub fn with_factory(make: Box<ApiFactory>, clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            make,
            apis: Mutex::new(HashMap::new()),
            paused_until: Mutex::new(HashMap::new()),
        })
    }

    pub fn now(&self) -> u64 {
        self.clock.now()
    }

    /// The unix second this API's requests may resume, while it is paused.
    pub fn paused_until(&self, url: &str) -> Option<u64> {
        let until = *self.paused_until.lock().unwrap().get(&origin_of(url))?;
        (until > self.now()).then_some(until)
    }

    fn api_for(&self, url: &str) -> Result<Arc<dyn AttestationApi>, AttestationError> {
        let base = base_of(url);
        let mut apis = self.apis.lock().unwrap();
        if let Some(a) = apis.get(&base) {
            return Ok(a.clone());
        }
        let a = (self.make)(&base)?;
        apis.insert(base, a.clone());
        Ok(a)
    }

    /// Pauses the API's origin after a 429, unless it is already paused.
    fn note(&self, url: &str, result: &Result<impl Sized, AttestationError>) {
        if matches!(result, Err(AttestationError::RateLimited)) {
            let now = self.now();
            self.paused_until
                .lock()
                .unwrap()
                .insert(origin_of(url), now + RATE_LIMIT_PAUSE_SECS);
        }
    }

    /// `GET /v2/messages/..`, unless the origin is paused, in which case no
    /// request is made and the answer is `RateLimited`.
    pub async fn messages(
        &self,
        url: &str,
        source_domain: u32,
        tx_hash: B256,
    ) -> Result<MessagesAnswer, AttestationError> {
        if self.paused_until(url).is_some() {
            return Err(AttestationError::RateLimited);
        }
        let r = self.api_for(url)?.messages(source_domain, tx_hash).await;
        self.note(url, &r);
        r
    }

    /// `POST /v2/reattest/{nonce}`, under the same gate.
    pub async fn reattest(
        &self,
        url: &str,
        nonce: B256,
    ) -> Result<ReattestResponse, AttestationError> {
        if self.paused_until(url).is_some() {
            return Err(AttestationError::RateLimited);
        }
        let r = self.api_for(url)?.reattest(nonce).await;
        self.note(url, &r);
        r
    }
}

/// Whether an attested message is the one `burn_message` (the `MessageSent`
/// bytes the burn emitted, with the nonce, the finality executed, the fee and
/// the expiry still unset) became. Every field the attester does not assign
/// must be the burn's own: a message for another amount, recipient, sender or
/// destination is never recorded.
pub fn matches_burn(burn_message: &[u8], attested: &CompleteMessage) -> Result<(), String> {
    let sent = MessageV2::decode(burn_message).map_err(|e| format!("burn message: {e}"))?;
    let got = MessageV2::decode(&attested.message).map_err(|e| format!("attested message: {e}"))?;
    let same_header = sent.version == got.version
        && sent.source_domain == got.source_domain
        && sent.destination_domain == got.destination_domain
        && sent.sender == got.sender
        && sent.recipient == got.recipient
        && sent.destination_caller == got.destination_caller
        && sent.min_finality_threshold == got.min_finality_threshold;
    if !same_header {
        return Err("header differs from the burn's".into());
    }
    let (a, b) = match (
        BurnMessageV2::decode(&sent.body),
        BurnMessageV2::decode(&got.body),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => return Err("a burn body does not decode".into()),
    };
    let same_body = a.version == b.version
        && a.burn_token == b.burn_token
        && a.mint_recipient == b.mint_recipient
        && a.amount == b.amount
        && a.message_sender == b.message_sender
        && a.max_fee == b.max_fee
        && a.hook_data == b.hook_data;
    if !same_body {
        return Err("burn body differs from the burn's".into());
    }
    if b.fee_executed > b.max_fee {
        return Err("feeExecuted above maxFee".into());
    }
    if attested.expiration_block.is_none() {
        return Err("no expirationBlock".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Bytes, U256};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An API that answers from a script and counts its calls.
    struct Scripted {
        calls: AtomicUsize,
        answer: Mutex<Result<MessagesAnswer, AttestationError>>,
    }

    impl Scripted {
        fn new(answer: Result<MessagesAnswer, AttestationError>) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                answer: Mutex::new(answer),
            })
        }
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl AttestationApi for Scripted {
        async fn messages(&self, _: u32, _: B256) -> Result<MessagesAnswer, AttestationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answer.lock().unwrap().clone()
        }
        async fn reattest(&self, nonce: B256) -> Result<ReattestResponse, AttestationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answer
                .lock()
                .unwrap()
                .clone()
                .map(|_| ReattestResponse {
                    message: String::new(),
                    nonce,
                })
        }
    }

    const TX: B256 = B256::repeat_byte(1);
    const A: &str = "https://attestation-a.example.invalid";
    const B: &str = "https://attestation-b.example.invalid";

    #[tokio::test]
    async fn a_429_pauses_every_request_to_that_origin_for_five_minutes() {
        let api = Scripted::new(Err(AttestationError::RateLimited));
        let clock = ManualClock::new(1_000);
        let hub = AttestationHub::with_api(api.clone(), clock.clone());
        assert_eq!(
            hub.messages(A, 6, TX).await,
            Err(AttestationError::RateLimited)
        );
        assert_eq!(api.calls(), 1);
        assert_eq!(hub.paused_until(A), Some(1_000 + RATE_LIMIT_PAUSE_SECS));
        // Another path to the same origin, a GET or a POST, makes no request.
        assert!(hub.messages(&format!("{A}/"), 6, TX).await.is_err());
        assert!(hub.reattest(A, TX).await.is_err());
        assert_eq!(api.calls(), 1);
        // Another origin is not paused.
        assert_eq!(hub.paused_until(B), None);
        assert!(hub.messages(B, 6, TX).await.is_err());
        assert_eq!(api.calls(), 2);
        // The pause ends after exactly five minutes, and is not extended by
        // the requests refused meanwhile.
        clock.advance(RATE_LIMIT_PAUSE_SECS - 1);
        assert!(hub.paused_until(A).is_some());
        assert!(hub.messages(A, 6, TX).await.is_err());
        assert_eq!(api.calls(), 2);
        clock.advance(1);
        assert_eq!(hub.paused_until(A), None);
        *api.answer.lock().unwrap() = Ok(MessagesAnswer::Pending);
        assert_eq!(hub.messages(A, 6, TX).await, Ok(MessagesAnswer::Pending));
        assert_eq!(api.calls(), 3);
    }

    #[tokio::test]
    async fn other_failures_pause_nothing() {
        for err in [
            AttestationError::Transport("connection refused".into()),
            AttestationError::Status(503, "unavailable".into()),
            AttestationError::Malformed("not json".into()),
        ] {
            let api = Scripted::new(Err(err));
            let hub = AttestationHub::with_api(api.clone(), ManualClock::new(1_000));
            assert!(hub.messages(A, 6, TX).await.is_err());
            assert_eq!(hub.paused_until(A), None);
            assert!(hub.messages(A, 6, TX).await.is_err());
            assert_eq!(api.calls(), 2);
        }
    }

    fn burn_and_attested() -> (Vec<u8>, CompleteMessage) {
        let body = |fee: u64, exp: u64| {
            BurnMessageV2 {
                version: 1,
                burn_token: B256::repeat_byte(1),
                mint_recipient: B256::repeat_byte(2),
                amount: U256::from(5u8),
                message_sender: B256::repeat_byte(3),
                max_fee: U256::from(10u8),
                fee_executed: U256::from(fee),
                expiration_block: U256::from(exp),
                hook_data: Bytes::new(),
            }
            .encode()
        };
        let msg = |nonce: B256, executed: u32, body: Vec<u8>| {
            MessageV2 {
                version: 1,
                source_domain: 6,
                destination_domain: 7,
                nonce,
                sender: B256::repeat_byte(4),
                recipient: B256::repeat_byte(5),
                destination_caller: B256::ZERO,
                min_finality_threshold: 2000,
                finality_threshold_executed: executed,
                body: Bytes::from(body),
            }
            .encode()
        };
        let sent = msg(B256::ZERO, 0, body(0, 0));
        let attested = msg(B256::repeat_byte(9), 2000, body(1, 777));
        (
            sent,
            CompleteMessage {
                message: Bytes::from(attested),
                attestation: Bytes::from(vec![1u8]),
                nonce: B256::repeat_byte(9),
                expiration_block: Some(777),
                finality_threshold_executed: 2000,
            },
        )
    }

    fn complete_body(c: &CompleteMessage) -> String {
        serde_json::json!({
            "sourceTxHash": TX.to_string(),
            "messages": [{
                "message": c.message.to_string(),
                "attestation": c.attestation.to_string(),
                "eventNonce": "1",
                "cctpVersion": 2,
                "status": "complete",
                "decodedMessage": null,
                "delayReason": null
            }]
        })
        .to_string()
    }

    /// The real client against a local HTTP server: the paths and the query
    /// it sends, and how each status reads.
    #[tokio::test]
    async fn the_iris_client_speaks_the_documented_http() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let (_, attested) = burn_and_attested();
        let server = MockServer::start().await;
        let client = IrisClient::new(&format!("{}/", server.uri())).unwrap();

        Mock::given(method("GET"))
            .and(path("/v2/messages/6"))
            .and(query_param("transactionHash", TX.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_string(complete_body(&attested)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        match client.messages(6, TX).await.unwrap() {
            MessagesAnswer::Messages(list) => {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0].complete.as_ref().unwrap().nonce, attested.nonce);
            }
            other => panic!("{other:?}"),
        }

        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_string(r#"{"code":404,"message":"Not found."}"#),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert_eq!(client.messages(6, TX).await, Ok(MessagesAnswer::Pending));

        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert_eq!(
            client.messages(6, TX).await,
            Err(AttestationError::RateLimited)
        );

        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(matches!(
            client.messages(6, TX).await,
            Err(AttestationError::Status(503, _))
        ));

        // A body that is not JSON is malformed, never pending.
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(matches!(
            client.messages(6, TX).await,
            Err(AttestationError::Malformed(_))
        ));

        // The re-attestation is a POST with the nonce in the path, no body.
        server.reset().await;
        let nonce = B256::repeat_byte(9);
        Mock::given(method("POST"))
            .and(path(format!("/v2/reattest/{nonce}")))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                serde_json::json!({"message": "requested", "nonce": nonce.to_string()}).to_string(),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(client.reattest(nonce).await.unwrap().is_for(nonce));

        // An answer for another nonce is refused.
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                serde_json::json!({"message": "requested", "nonce": "7"}).to_string(),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(matches!(
            client.reattest(nonce).await,
            Err(AttestationError::Malformed(_))
        ));
    }

    #[tokio::test]
    async fn an_oversize_answer_is_a_transport_error() {
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let client = IrisClient::new(&server.uri()).unwrap();
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("x".repeat(MAX_BODY_BYTES + 1)),
            )
            .mount(&server)
            .await;
        assert!(matches!(
            client.messages(6, TX).await,
            Err(AttestationError::Transport(why)) if why.contains("larger")
        ));
        // At the cap it is read (and is then malformed, not transport).
        server.reset().await;
        Mock::given(wiremock::matchers::method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(MAX_BODY_BYTES)))
            .mount(&server)
            .await;
        assert!(matches!(
            client.messages(6, TX).await,
            Err(AttestationError::Malformed(_))
        ));
    }

    /// Two path prefixes on one host are two clients, behind one 429 gate.
    #[tokio::test]
    async fn the_client_is_keyed_by_the_base_url_and_the_gate_by_the_origin() {
        let made = Arc::new(Mutex::new(Vec::<String>::new()));
        let m = made.clone();
        let clock = ManualClock::new(1_000);
        let hub = AttestationHub::with_factory(
            Box::new(move |base| {
                m.lock().unwrap().push(base.to_string());
                Ok(Scripted::new(Err(AttestationError::RateLimited)) as Arc<dyn AttestationApi>)
            }),
            clock.clone(),
        );
        let (a, b) = (
            "https://Host.example.invalid/one/",
            "https://host.example.invalid/two",
        );
        assert!(hub.messages(a, 6, TX).await.is_err());
        // The same host's other path is gated, though its client is not made.
        assert!(hub.paused_until(b).is_some());
        assert!(hub.messages(b, 6, TX).await.is_err());
        assert_eq!(
            *made.lock().unwrap(),
            vec!["https://host.example.invalid/one".to_string()]
        );
        clock.advance(RATE_LIMIT_PAUSE_SECS);
        assert!(hub.messages(b, 6, TX).await.is_err());
        assert_eq!(
            made.lock().unwrap().len(),
            2,
            "another path, another client"
        );
    }

    #[tokio::test]
    async fn a_connection_that_fails_is_a_transport_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let client = IrisClient::new(&url).unwrap();
        assert!(matches!(
            client.messages(6, TX).await,
            Err(AttestationError::Transport(_))
        ));
    }

    #[test]
    fn an_attested_message_must_be_the_burns_own() {
        let (sent, ok) = burn_and_attested();
        assert_eq!(matches_burn(&sent, &ok), Ok(()));

        // Another amount, recipient or destination is refused.
        let tweak = |f: &dyn Fn(&mut MessageV2, &mut BurnMessageV2)| {
            let mut m = MessageV2::decode(&ok.message).unwrap();
            let mut b = BurnMessageV2::decode(&m.body).unwrap();
            f(&mut m, &mut b);
            m.body = Bytes::from(b.encode());
            CompleteMessage {
                message: Bytes::from(m.encode()),
                ..ok.clone()
            }
        };
        let cases = [
            tweak(&|_, b| b.amount += U256::from(1u8)),
            tweak(&|_, b| b.mint_recipient = B256::repeat_byte(0xee)),
            tweak(&|_, b| b.max_fee = U256::from(11u8)),
            tweak(&|m, _| m.destination_domain = 8),
            tweak(&|m, _| m.destination_caller = B256::repeat_byte(1)),
            tweak(&|_, b| b.fee_executed = U256::from(11u8)),
            tweak(&|_, b| b.hook_data = Bytes::from(vec![1u8])),
            tweak(&|m, _| m.version = 2),
            tweak(&|m, _| m.source_domain = 5),
            tweak(&|m, _| m.sender = B256::repeat_byte(0xee)),
            tweak(&|m, _| m.recipient = B256::repeat_byte(0xee)),
            tweak(&|m, _| m.min_finality_threshold = 1000),
            tweak(&|_, b| b.version = 2),
            tweak(&|_, b| b.message_sender = B256::repeat_byte(0xee)),
            tweak(&|_, b| b.burn_token = B256::repeat_byte(0xee)),
        ];
        for bad in cases {
            assert!(matches_burn(&sent, &bad).is_err());
        }
        let no_expiry = CompleteMessage {
            expiration_block: None,
            ..ok.clone()
        };
        assert!(matches_burn(&sent, &no_expiry).is_err());
        assert_eq!(ok.finality_threshold_executed, 2000);
    }
}
