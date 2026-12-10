//! Held clients (amendment 0010): request signing (`REQ-CL-6`) and the list of
//! a client's token deposits (`REQ-CL-7`).

use crate::config::{ClientSecret, Config, HeldClient};
use crate::db::{ClientDepositRow, Db, Release, SweepRecord};
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// How far a request's timestamp may be from evmhot's clock, either way.
pub const SIGNATURE_WINDOW_SECS: i64 = 300;
/// Default and largest page of `REQ-CL-7`.
pub const DEFAULT_LIMIT: u32 = 100;
pub const MAX_LIMIT: u32 = 500;

/// The string a client signs (amendment 0010 A4): method, the request target
/// exactly as sent, the timestamp header exactly, and the body's SHA-256.
pub fn string_to_sign(method: &str, path_with_query: &str, timestamp: &str, body: &[u8]) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        path_with_query,
        timestamp,
        hex::encode(Sha256::digest(body))
    )
}

/// Lowercase hex HMAC-SHA256 of the string to sign.
pub fn sign(
    secret: &[u8],
    method: &str,
    path_with_query: &str,
    timestamp: &str,
    body: &[u8],
) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(string_to_sign(method, path_with_query, timestamp, body).as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// The headers of a signed request, as received.
pub struct SignedHeaders<'a> {
    pub client: Option<&'a str>,
    pub timestamp: Option<&'a str>,
    pub signature: Option<&'a str>,
}

/// `REQ-CL-6`: the client a request is signed by, or `None` (answered `401`
/// without saying which check failed). `path_client` is the client named in
/// the path, when the route has one.
pub fn verify<'c>(
    config: &'c Config,
    headers: &SignedHeaders<'_>,
    path_client: Option<&str>,
    method: &str,
    path_with_query: &str,
    body: &[u8],
    now_unix: i64,
) -> Option<&'c str> {
    let name = headers.client?;
    let (name, secret): (&String, &ClientSecret) = config.client_secrets.get_key_value(name)?;
    if path_client.is_some_and(|p| p != name) {
        return None;
    }
    let timestamp = headers.timestamp?;
    if timestamp.is_empty() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ts: i64 = timestamp.parse().ok()?;
    if (now_unix - ts).abs() > SIGNATURE_WINDOW_SECS {
        return None;
    }
    let given = hex::decode(headers.signature?).ok()?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&secret.0).ok()?;
    mac.update(string_to_sign(method, path_with_query, timestamp, body).as_bytes());
    // Constant-time comparison.
    mac.verify_slice(&given).ok()?;
    Some(name.as_str())
}

/// The `status` filter of `REQ-CL-7`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusFilter {
    Held,
    Releasing,
    Swept,
    Review,
    All,
}

impl StatusFilter {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "held" => Self::Held,
            "releasing" => Self::Releasing,
            "swept" => Self::Swept,
            "review" => Self::Review,
            "all" => Self::All,
            _ => return None,
        })
    }

    /// The stored statuses it covers, and whether a release is required
    /// (`Some(true)`), refused (`Some(false)`) or either (`None`): a
    /// `detected` deposit is `held` without a release and `releasing` with one.
    fn stored(self) -> (&'static [&'static str], Option<bool>) {
        match self {
            Self::Held => (&["detected"], Some(false)),
            Self::Releasing => (&["detected"], Some(true)),
            Self::Swept => (&["swept"], None),
            Self::Review => (&["needs_review", "failed"], None),
            Self::All => (&["detected", "swept", "needs_review", "failed"], None),
        }
    }
}

/// A parsed `REQ-CL-7` query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListQuery {
    pub status: StatusFilter,
    pub limit: u32,
    /// Exclusive: deposits recorded after this position.
    pub after: i64,
}

/// Parses the query string of `REQ-CL-7`; `Err` is a `400` message.
pub fn parse_list_query(query: Option<&str>) -> Result<ListQuery, String> {
    let mut out = ListQuery {
        status: StatusFilter::Held,
        limit: DEFAULT_LIMIT,
        after: 0,
    };
    let mut seen: Vec<String> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        if seen.contains(&k.to_string()) {
            return Err(format!("{k} is given twice"));
        }
        seen.push(k.to_string());
        match k.as_ref() {
            "status" => {
                out.status = StatusFilter::parse(&v).ok_or_else(|| format!("unknown status {v}"))?
            }
            "limit" => {
                let n: u32 = v
                    .parse()
                    .map_err(|_| format!("limit {v} is not a number"))?;
                if !(1..=MAX_LIMIT).contains(&n) {
                    return Err(format!("limit is 1 to {MAX_LIMIT}"));
                }
                out.limit = n;
            }
            "cursor" => {
                let n: i64 = v.parse().map_err(|_| "malformed cursor".to_string())?;
                if n < 0 {
                    return Err("malformed cursor".to_string());
                }
                out.after = n;
            }
            _ => {}
        }
    }
    Ok(out)
}

/// One deposit of `REQ-CL-7`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClientDeposit {
    pub id: String,
    pub registration_id: String,
    pub address: String,
    pub chain: String,
    pub chain_id: Option<u64>,
    pub tx_hash: String,
    pub log_index: u64,
    pub block_number: Option<u64>,
    pub block_hash: Option<String>,
    pub from_address: Option<String>,
    pub token_address: String,
    pub token_symbol: String,
    pub token_decimals: Option<u8>,
    pub amount: String,
    pub status: &'static str,
    pub review_kind: Option<String>,
    /// The release, if the client commanded one (amendment 0010 A6).
    pub release: Option<ReleaseView>,
}

/// A release as listed (`REQ-CL-7`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReleaseView {
    pub operation_id: String,
    pub to: String,
    pub amount: String,
    /// Unix seconds.
    pub requested_at: i64,
    /// The `deposit_swept` 1.0.0 entries recorded so far.
    pub sweeps: Vec<SweepView>,
}

/// One sweep of a release, as `deposit_swept` 1.0.0 names its fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SweepView {
    pub sweep_tx_hash: String,
    pub sweep_block_number: u64,
    pub sweep_block_hash: String,
    pub sweep_log_index: u64,
    pub sweep_amount: String,
    pub sweep_target: Option<String>,
}

pub(crate) fn sweep_views(sweeps: Vec<SweepRecord>) -> Vec<SweepView> {
    sweeps
        .into_iter()
        .map(|s| SweepView {
            sweep_tx_hash: s.sweep_tx_hash,
            sweep_block_number: s.sweep_block_number,
            sweep_block_hash: s.sweep_block_hash,
            sweep_log_index: s.sweep_log_index,
            sweep_amount: s.sweep_amount,
            sweep_target: s.sweep_target,
        })
        .collect()
}

fn release_view(db: &Db, release: &Release) -> anyhow::Result<ReleaseView> {
    Ok(ReleaseView {
        operation_id: release.operation_id.clone(),
        to: release.to_address.clone(),
        amount: release.amount.clone(),
        requested_at: release.requested_at,
        sweeps: sweep_views(db.get_sweeps(&release.chain, &release.deposit_key)?),
    })
}

/// A page of `REQ-CL-7`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClientDepositsPage {
    pub deposits: Vec<ClientDeposit>,
    pub next_cursor: Option<String>,
}

fn listed(db: &Db, row: ClientDepositRow, config: &Config) -> anyhow::Result<ClientDeposit> {
    let release = match &row.release {
        Some(r) => Some(release_view(db, r)?),
        None => None,
    };
    let (status, review_kind) = match row.status.as_str() {
        "detected" if release.is_some() => ("releasing", None),
        "detected" => ("held", None),
        "swept" => ("swept", None),
        "failed" => (
            "review",
            Some(row.review_kind.unwrap_or_else(|| "failed".to_string())),
        ),
        _ => ("review", row.review_kind),
    };
    Ok(ClientDeposit {
        id: format!("{}:{}:{}", row.chain, row.tx_hash, row.log_index),
        chain_id: config.chain(&row.chain).map(|c| c.chain_id),
        registration_id: row.account_id,
        address: row.address,
        chain: row.chain,
        tx_hash: row.tx_hash,
        log_index: row.log_index,
        block_number: row.block_number,
        block_hash: row.block_hash,
        from_address: row.from_address,
        token_address: row.token_address,
        token_symbol: row.token_symbol,
        token_decimals: row.token_decimals,
        amount: row.amount,
        status,
        review_kind,
        release,
    })
}

/// The held client of this name, as the first network sees it.
pub(crate) fn held_client<'c>(config: &'c Config, client: &str) -> Option<&'c HeldClient> {
    config
        .chains
        .first()
        .and_then(|c| c.clients.iter().find(|h| h.name == client))
}

/// The registrations that belong to a client (`REQ-CL-1`).
pub fn client_registrations(
    client: &HeldClient,
    registrations: &[(String, String)],
) -> Vec<String> {
    registrations
        .iter()
        .filter(|(_, url)| client.url.matches(url))
        .map(|(id, _)| id.clone())
        .collect()
}

/// `REQ-CL-7`: one page of a client's token deposits, oldest first.
pub fn list_deposits(
    db: &Db,
    config: &Config,
    client: &str,
    query: ListQuery,
) -> anyhow::Result<ClientDepositsPage> {
    let Some(held) = held_client(config, client) else {
        anyhow::bail!("unknown client {client}");
    };
    let ids = client_registrations(held, &db.list_registration_urls()?);
    let (statuses, released) = query.status.stored();
    let rows = db.client_erc20_deposits(&ids, statuses, released, query.after, query.limit + 1)?;
    let more = rows.len() > query.limit as usize;
    let rows: Vec<ClientDepositRow> = rows.into_iter().take(query.limit as usize).collect();
    let next_cursor = if more {
        rows.last().map(|r| r.seq.to_string())
    } else {
        None
    };
    Ok(ClientDepositsPage {
        deposits: rows
            .into_iter()
            .map(|r| listed(db, r, config))
            .collect::<anyhow::Result<_>>()?,
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    //! `REQ-CL-6`, `REQ-CL-7`: amendment 0010 A4's test vectors and checks.
    use super::*;
    use crate::config::ClientSecret;
    use crate::test_support::test_config;

    const SECRET: &[u8] = b"evmhot-test-vector-secret-not-for-use";
    const TS: &str = "1765350000";
    const POST_BODY: &str = r#"{"operation_id":"op-1","registration_id":"r-1","deposit_id":"polygon:0xab:3","to":"0x1111111111111111111111111111111111111111","amount":"5000000"}"#;

    #[test]
    fn req_cl_6_test_vectors_of_amendment_0010() {
        let get = "/evm/clients/rutent/deposits?status=held&limit=2";
        assert_eq!(
            string_to_sign("GET", get, TS, b""),
            format!("GET\n{get}\n{TS}\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            sign(SECRET, "GET", get, TS, b""),
            "dda3c68657324511ca9f0194699cc7a7f5321acfa23c8bda891de8909e52be3d"
        );
        assert_eq!(
            hex::encode(Sha256::digest(POST_BODY.as_bytes())),
            "4cc7066b85ebc349d9b8c7598e0515a8bfcfd8f649354f85e5474a70094f62c8"
        );
        assert_eq!(
            sign(SECRET, "POST", "/evm/sweep", TS, POST_BODY.as_bytes()),
            "23f06c235df32d3cf462624733b900a695aa5a44620238caa2861e4abdb8fed0"
        );
    }

    fn config() -> Config {
        let mut c = test_config("unused", "http://127.0.0.1:1");
        c.client_secrets
            .insert("rutent".into(), ClientSecret(SECRET.to_vec()));
        c
    }

    fn check(
        client: Option<&str>,
        ts: Option<&str>,
        sig: Option<&str>,
        path_client: Option<&str>,
        path: &str,
        now: i64,
    ) -> bool {
        let c = config();
        verify(
            &c,
            &SignedHeaders {
                client,
                timestamp: ts,
                signature: sig,
            },
            path_client,
            "GET",
            path,
            b"",
            now,
        )
        .is_some()
    }

    #[test]
    fn req_cl_6_every_failed_check_is_refused() {
        let path = "/evm/clients/rutent/deposits?status=held&limit=2";
        let good = sign(SECRET, "GET", path, TS, b"");
        let now: i64 = TS.parse().unwrap();
        let ok = |p: Option<&str>| check(Some("rutent"), Some(TS), Some(&good), p, path, now);
        assert!(ok(Some("rutent")));
        assert!(ok(None));
        // Within the window either way; outside it, refused.
        assert!(check(
            Some("rutent"),
            Some(TS),
            Some(&good),
            None,
            path,
            now + 300
        ));
        assert!(check(
            Some("rutent"),
            Some(TS),
            Some(&good),
            None,
            path,
            now - 300
        ));
        assert!(!check(
            Some("rutent"),
            Some(TS),
            Some(&good),
            None,
            path,
            now + 301
        ));
        assert!(!check(
            Some("rutent"),
            Some(TS),
            Some(&good),
            None,
            path,
            now - 301
        ));
        // The path's client is not the header's.
        assert!(!ok(Some("other")));
        // Unknown client, missing headers.
        assert!(!check(
            Some("other"),
            Some(TS),
            Some(&good),
            None,
            path,
            now
        ));
        assert!(!check(None, Some(TS), Some(&good), None, path, now));
        assert!(!check(Some("rutent"), None, Some(&good), None, path, now));
        assert!(!check(Some("rutent"), Some(TS), None, None, path, now));
        // A reordered query is another request target.
        assert!(!check(
            Some("rutent"),
            Some(TS),
            Some(&good),
            None,
            "/evm/clients/rutent/deposits?limit=2&status=held",
            now
        ));
        // A timestamp written another way is another string to sign.
        assert!(!check(
            Some("rutent"),
            Some("+1765350000"),
            Some(&good),
            None,
            path,
            now
        ));
        assert!(!check(
            Some("rutent"),
            Some(" 1765350000"),
            Some(&good),
            None,
            path,
            now
        ));
        // A wrong or malformed signature.
        let mut bad = good.clone();
        bad.replace_range(0..1, if &good[0..1] == "0" { "1" } else { "0" });
        assert!(!check(
            Some("rutent"),
            Some(TS),
            Some(&bad),
            None,
            path,
            now
        ));
        assert!(!check(
            Some("rutent"),
            Some(TS),
            Some("zz"),
            None,
            path,
            now
        ));
        // Uppercase hex decodes to the same bytes and is accepted.
        assert!(check(
            Some("rutent"),
            Some(TS),
            Some(&good.to_uppercase()),
            None,
            path,
            now
        ));
    }

    #[test]
    fn req_cl_7_query_defaults_and_refusals() {
        assert_eq!(
            parse_list_query(None).unwrap(),
            ListQuery {
                status: StatusFilter::Held,
                limit: DEFAULT_LIMIT,
                after: 0
            }
        );
        let q = parse_list_query(Some("status=all&limit=500&cursor=42")).unwrap();
        assert_eq!((q.status, q.limit, q.after), (StatusFilter::All, 500, 42));
        for bad in [
            "status=pending",
            "limit=0",
            "limit=501",
            "limit=x",
            "cursor=-1",
            "cursor=abc",
            "status=held&status=all",
        ] {
            assert!(parse_list_query(Some(bad)).is_err(), "{bad}");
        }
    }
}
