use alloy::primitives::{Address, U256};
use anyhow::{bail, Context, Result};
use dotenvy::dotenv;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::Path;
use std::str::FromStr;

#[derive(Clone, Debug, Default)]
pub struct MinDepositSettings {
    /// Per-token minimum deposit amounts keyed by lowercased token contract address.
    pub per_token: HashMap<String, U256>,
    /// Fallback minimum for ERC20 tokens not listed in `per_token`.
    pub default: U256,
    /// Minimum native (ETH/MATIC) deposit amount.
    pub native: U256,
}

impl MinDepositSettings {
    pub fn for_token(&self, token_addr: &str) -> U256 {
        self.per_token
            .get(&token_addr.to_lowercase())
            .copied()
            .unwrap_or(self.default)
    }
}

/// What a sweep target does with a token (REQ-SW-6).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// Token transfer to an address.
    Transfer,
    /// No sweep: deposits are detected and notified, and stay where they are
    /// until the target's kind changes (amendment 0003).
    Hold,
    /// Burn the token over Circle's CCTP V2 and mint it to a recipient on
    /// another configured network (amendment 0008, `REQ-SW-16`).
    CctpBurn,
}

/// A `[chains.token_targets."0x..."]` table, as written.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenTargetRaw {
    pub kind: TargetKind,
    #[serde(default)]
    pub address: Option<String>,
    /// Minimum per sweep, in the token's minor units (REQ-SW-7).
    #[serde(default)]
    pub min: Option<String>,
    /// Maximum per sweep, in the token's minor units (REQ-SW-7).
    #[serde(default)]
    pub max: Option<String>,
    /// This address admits only this token (REQ-SW-8).
    #[serde(default)]
    pub admits_only: bool,
    /// Each sweep needs one refund address: never mix senders (REQ-SW-12).
    #[serde(default)]
    pub per_sender: bool,
    /// Each inbound deposit is swept on its own, never combined with another,
    /// not even from the same sender.
    #[serde(default)]
    pub per_transfer: bool,
    /// Also deliver every token `deposit_swept` for a deposit settled into this
    /// target to this URL (the swap service), with its own bearer token.
    #[serde(default)]
    pub notify_url: Option<String>,
    /// Name of the environment variable that holds that bearer token.
    #[serde(default)]
    pub notify_token_env: Option<String>,
    // The keys below are for kind "cctp_burn" only (REQ-SW-16, REQ-SW-19).
    /// CCTP V2 `TokenMessengerV2` on this network.
    #[serde(default)]
    pub token_messenger: Option<String>,
    /// CCTP V2 `MessageTransmitterV2` on the destination.
    #[serde(default)]
    pub message_transmitter: Option<String>,
    /// The destination network's name; must be a configured network.
    #[serde(default)]
    pub destination: Option<String>,
    /// The token the mint pays on the destination.
    #[serde(default)]
    pub destination_token: Option<String>,
    #[serde(default)]
    pub source_domain: Option<u32>,
    #[serde(default)]
    pub destination_domain: Option<u32>,
    /// The address the mint pays on the destination.
    #[serde(default)]
    pub mint_recipient: Option<String>,
    /// Circle's attestation API base URL.
    #[serde(default)]
    pub attestation_url: Option<String>,
    /// Default 2000 (standard transfer).
    #[serde(default)]
    pub min_finality_threshold: Option<u32>,
    /// In the token's minor units; default 0.
    #[serde(default)]
    pub max_fee: Option<String>,
    /// Webhook URLs (origin and exact path) of the registrations it serves.
    #[serde(default)]
    pub clients: Option<Vec<String>>,
    /// `"hold"` or a target table that is not `cctp_burn`.
    #[serde(default)]
    pub others: Option<OthersRaw>,
}

/// `others` as written: the keyword `"hold"`, or a full target table.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum OthersRaw {
    Keyword(String),
    Table(Box<TokenTargetRaw>),
}

impl TokenTargetRaw {
    /// The names of the `cctp_burn`-only keys this table sets.
    fn cctp_keys_set(&self) -> Vec<&'static str> {
        let set = [
            ("token_messenger", self.token_messenger.is_some()),
            ("message_transmitter", self.message_transmitter.is_some()),
            ("destination", self.destination.is_some()),
            ("destination_token", self.destination_token.is_some()),
            ("source_domain", self.source_domain.is_some()),
            ("destination_domain", self.destination_domain.is_some()),
            ("mint_recipient", self.mint_recipient.is_some()),
            ("attestation_url", self.attestation_url.is_some()),
            (
                "min_finality_threshold",
                self.min_finality_threshold.is_some(),
            ),
            ("max_fee", self.max_fee.is_some()),
            ("clients", self.clients.is_some()),
            ("others", self.others.is_some()),
        ];
        set.into_iter()
            .filter(|(_, s)| *s)
            .map(|(k, _)| k)
            .collect()
    }
}

/// The standard-transfer finality threshold, and the only one built.
pub const CCTP_STANDARD_FINALITY: u32 = 2000;

/// A registration client of a `cctp_burn` target: a webhook URL's normalized
/// origin and its exact path (`REQ-SW-19`, amendment 0008 A1a).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientUrl {
    /// `scheme://host[:port]`: scheme and host in lowercase (IDNA for a
    /// non-ASCII host), the port dropped when it is the scheme's default.
    pub origin: String,
    /// The path as the URL parser leaves it, compared exactly. `/` is the
    /// root; any other path has no trailing slash.
    pub path: String,
}

impl ClientUrl {
    /// A configured client. Refuses what could never match a registration or
    /// would match more than one path: a non-http(s) scheme, credentials, a
    /// query or fragment (even an empty one), a trailing slash after the
    /// root, or no host.
    pub fn parse_config(raw: &str) -> Result<Self> {
        let url = url::Url::parse(raw).with_context(|| format!("not a URL: {raw}"))?;
        if raw.contains('?') || raw.contains('#') {
            bail!("{raw}: a client URL has no query or fragment");
        }
        if url.path().len() > 1 && url.path().ends_with('/') {
            bail!("{raw}: a client URL's path has no trailing slash");
        }
        Self::from_url(&url).with_context(|| {
            format!("{raw}: a client URL is http(s), with a host and no credentials")
        })
    }

    /// A registration's webhook URL in comparable form; `None` when it is
    /// not one that can match any client (not http(s), credentials, a query
    /// or a fragment).
    pub fn of_registration(raw: &str) -> Option<Self> {
        if raw.contains('?') || raw.contains('#') {
            return None;
        }
        Self::from_url(&url::Url::parse(raw).ok()?)
    }

    fn from_url(url: &url::Url) -> Option<Self> {
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let host = url.host_str().filter(|h| !h.is_empty())?;
        let origin = match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        };
        Some(Self {
            origin,
            path: url.path().to_string(),
        })
    }

    /// Whether a registration's webhook URL is this client: the same origin
    /// and exactly the same path. Another path on the origin is not a match.
    pub fn matches(&self, registration_url: &str) -> bool {
        Self::of_registration(registration_url).as_ref() == Some(self)
    }
}

impl std::fmt::Display for ClientUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.origin, self.path)
    }
}

/// The keys of a `cctp_burn` target (`REQ-SW-16`, `REQ-SW-19`), validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CctpBurnTarget {
    /// `TokenMessengerV2` on this network.
    pub token_messenger: Address,
    /// `MessageTransmitterV2` on the destination.
    pub message_transmitter: Address,
    /// The destination network's name.
    pub destination: String,
    pub destination_token: Address,
    pub source_domain: u32,
    pub destination_domain: u32,
    pub mint_recipient: Address,
    /// Without a trailing slash.
    pub attestation_url: String,
    pub min_finality_threshold: u32,
    pub max_fee: U256,
    /// The registrations this target serves, never empty.
    pub clients: Vec<ClientUrl>,
    /// Where every other registration's deposits of the token go: a `hold`
    /// target or a non-`cctp_burn` target.
    pub others: Box<SweepTarget>,
}

/// A validated sweep target for one token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepTarget {
    pub kind: TargetKind,
    /// Lowercased `0x` address. `None` only for `Hold`.
    pub address: Option<String>,
    pub min: Option<U256>,
    pub max: Option<U256>,
    pub admits_only: bool,
    pub per_sender: bool,
    pub per_transfer: bool,
    /// Second destination for `deposit_swept`. The token itself is read from the
    /// environment variable `notify_token_env` names, never kept in the config.
    pub notify_url: Option<String>,
    pub notify_token_env: Option<String>,
    /// The `cctp_burn` keys; `Some` exactly when `kind` is `CctpBurn`.
    pub cctp: Option<CctpBurnTarget>,
}

impl SweepTarget {
    fn plain(address: String) -> Self {
        Self {
            kind: TargetKind::Transfer,
            address: Some(address),
            min: None,
            max: None,
            admits_only: false,
            per_sender: false,
            per_transfer: false,
            notify_url: None,
            notify_token_env: None,
            cctp: None,
        }
    }

    fn hold() -> Self {
        Self {
            kind: TargetKind::Hold,
            address: None,
            ..Self::plain(String::new())
        }
    }

    /// Whether a registration's webhook URL is one of this target's clients.
    /// Only a `cctp_burn` target has clients.
    pub fn serves_client(&self, registration_url: &str) -> bool {
        self.cctp.as_ref().is_some_and(|c| {
            c.clients
                .iter()
                .any(|client| client.matches(registration_url))
        })
    }

    /// The target a deposit of this registration routes to (`REQ-SW-2`,
    /// `REQ-SW-19`). A target that is not `cctp_burn` serves everyone. A
    /// `cctp_burn` target serves its listed clients; every other registration
    /// gets its `others` target, never the network's default target.
    pub fn route_for(&self, registration_url: &str) -> &SweepTarget {
        match &self.cctp {
            Some(cctp) if !self.serves_client(registration_url) => &cctp.others,
            _ => self,
        }
    }
}

/// The next sweep for an amount still to be swept (REQ-SW-7). One part is sent
/// at a time (each needs its own receipt before the address signs again), and
/// the amount is planned again after each.
///
/// - Nothing, if the amount is zero or below `min` (it waits).
/// - All of it, when there is no `max` or it fits.
/// - `even` (per_transfer): `ceil(amount / ceil(amount / max))`, so a deposit's
///   parts are near equal and the last is never a stub.
/// - Otherwise `max`; when the tail would fall below `min`, the part is cut so the
///   tail is exactly `min` (if both can stay in bounds; if not, the tail is dust
///   that waits for later deposits).
pub fn next_sweep_part(
    remaining: U256,
    min: Option<U256>,
    max: Option<U256>,
    even: bool,
) -> Option<U256> {
    let min = min.unwrap_or(U256::ZERO);
    if remaining.is_zero() || remaining < min {
        return None;
    }
    let Some(max) = max.filter(|m| !m.is_zero()) else {
        return Some(remaining);
    };
    if remaining <= max {
        return Some(remaining);
    }
    if even {
        let parts = remaining.div_ceil(max);
        return Some(remaining.div_ceil(parts));
    }
    let tail = remaining - max;
    if tail < min && remaining >= min + min {
        return Some(remaining - min);
    }
    Some(max)
}

/// Per-chain configuration loaded from `chains.toml`. An unknown key is an
/// error: a setting that is silently ignored (a misspelt one, or one an older
/// template carried for a feature that is not built) is worse than a refusal.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainConfigRaw {
    pub name: String,
    pub chain_id: u64,
    /// One endpoint. Optional when `rpc_urls` is given; when both are, this one
    /// comes first in the pool.
    #[serde(default)]
    pub rpc_url: Option<String>,
    /// A pool of endpoints for reads to rotate or fail over across (amendment
    /// 0006). http(s) only when there is more than one.
    #[serde(default)]
    pub rpc_urls: Vec<String>,
    pub treasury_address: String,
    pub faucet_address: String,
    #[serde(default = "default_existential_deposit")]
    pub existential_deposit: String,
    /// Faucet balance, in wei, below which `faucet_low` is raised (amendment
    /// 0007, `REQ-FC-4`). Default: `FAUCET_LOW_TOP_UPS` top-ups.
    #[serde(default)]
    pub faucet_low_balance: Option<String>,
    #[serde(default)]
    pub allowed_token_addresses: Vec<String>,
    #[serde(default)]
    pub min_deposit_default: Option<String>,
    #[serde(default)]
    pub min_deposit_native: Option<String>,
    /// Map of token address -> raw amount string
    #[serde(default)]
    pub min_deposits: HashMap<String, String>,
    /// Map of token contract address -> sweep destination. Unlisted tokens
    /// (and native ETH) use `treasury_address`.
    #[serde(default)]
    pub token_treasuries: HashMap<String, String>,
    /// Map of token contract address -> sweep target table (kind, address,
    /// bounds, admission, per-sender). A token may appear here or in
    /// `token_treasuries`, not both.
    #[serde(default)]
    pub token_targets: HashMap<String, TokenTargetRaw>,
    #[serde(default = "default_block_offset")]
    pub block_offset_from_head: u64,
    #[serde(default = "default_poll_interval")]
    pub poll_interval: u64,
    #[serde(default = "default_get_logs_max_retries")]
    pub get_logs_max_retries: u32,
    #[serde(default = "default_get_logs_delay_ms")]
    pub get_logs_delay_ms: u64,
    /// Block span per ranged `eth_getLogs` call when the monitor is far behind head.
    /// A soft performance hint, not a correctness knob: the monitor bisects any range
    /// that a provider rejects as too large, regardless of this setting.
    #[serde(default = "default_catch_up_chunk_size")]
    pub catch_up_chunk_size: u64,
    /// Max number of blocks fetched concurrently for native-transfer scanning while
    /// draining a backlog.
    #[serde(default = "default_block_fetch_concurrency")]
    pub block_fetch_concurrency: u64,
}

/// The smallest `block_offset_from_head` allowed with more than one RPC endpoint.
pub const MIN_POOL_BLOCK_OFFSET: u64 = 10;

/// Top-ups' worth of gas the default `faucet_low_balance` keeps in reserve
/// (amendment 0007).
pub const FAUCET_LOW_TOP_UPS: u64 = 20;

/// `faucet_low_balance` as configured, or `FAUCET_LOW_TOP_UPS` top-ups.
fn resolve_faucet_low_balance(
    chain: &str,
    configured: Option<&str>,
    existential_deposit: &str,
) -> Result<U256> {
    let wei = |field: &str, v: &str| -> Result<U256> {
        let v = v.trim();
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            bail!("chain '{chain}': {field} must be an amount in wei (decimal digits)");
        }
        U256::from_str(v).with_context(|| format!("chain '{chain}': {field} is out of range"))
    };
    let floor = match configured {
        Some(v) => wei("faucet_low_balance", v)?,
        None => wei("existential_deposit", existential_deposit)?
            .saturating_mul(U256::from(FAUCET_LOW_TOP_UPS)),
    };
    if floor.is_zero() {
        if configured.is_some() {
            bail!("chain '{chain}': faucet_low_balance must be above zero");
        }
        bail!(
            "chain '{chain}': existential_deposit is zero, so the default faucet_low_balance \
             ({FAUCET_LOW_TOP_UPS} top-ups) is zero too; set faucet_low_balance"
        );
    }
    Ok(floor)
}

fn default_existential_deposit() -> String {
    "10000000000000000".to_string()
}

fn default_block_offset() -> u64 {
    20
}

fn default_poll_interval() -> u64 {
    10
}

fn default_get_logs_max_retries() -> u32 {
    30
}

fn default_get_logs_delay_ms() -> u64 {
    50
}

fn default_catch_up_chunk_size() -> u64 {
    500
}

fn default_block_fetch_concurrency() -> u64 {
    10
}

#[derive(Clone, Debug, Deserialize)]
struct ChainsFile {
    chains: Vec<ChainConfigRaw>,
    /// `[clients.<name>]` tables (amendment 0010 A1).
    #[serde(default)]
    clients: std::collections::BTreeMap<String, ClientRaw>,
}

/// A `[clients.<name>]` table, as written (amendment 0010 A1).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientRaw {
    pub url: String,
    pub secret_env: String,
    #[serde(default)]
    pub hold_senders: Vec<String>,
    /// Network name -> token contract -> destination addresses.
    #[serde(default)]
    pub destinations:
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, Vec<String>>>,
}

/// A client whose registrations' token deposits are held until it commands a
/// sweep (`REQ-CL-1` to `REQ-CL-5`), as one network sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldClient {
    pub name: String,
    pub url: ClientUrl,
    /// Name of the environment variable that holds the HMAC secret; the secret
    /// itself is in `Config::client_secrets`, never here (`REQ-CL-2`).
    pub secret_env: String,
    /// Senders whose deposits go to review, never released (`REQ-CL-5`).
    pub hold_senders: Vec<Address>,
    /// Lowercased token contract on this network -> allowed destinations.
    pub destinations: HashMap<String, Vec<Address>>,
}

impl HeldClient {
    /// `REQ-CL-5`: exact 20-byte comparison; an unparsable sender is never held.
    pub fn holds_sender(&self, from_address: Option<&str>) -> bool {
        from_address
            .and_then(|s| Address::from_str(s.trim()).ok())
            .is_some_and(|a| self.hold_senders.contains(&a))
    }

    /// `REQ-CL-3`, `REQ-CL-8`: whether `to` is an allowed destination of `token`.
    pub fn allows_destination(&self, token: &str, to: &Address) -> bool {
        self.destinations
            .get(&normalize_token_address(token))
            .is_some_and(|d| d.contains(to))
    }
}

/// Validated per-chain runtime configuration.
#[derive(Clone, Debug)]
pub struct ChainConfig {
    pub name: String,
    pub chain_id: u64,
    /// The first endpoint of the pool.
    pub rpc_url: String,
    /// Every endpoint, `rpc_url` first, without repeats.
    pub rpc_urls: Vec<String>,
    pub treasury_address: String,
    pub faucet_address: String,
    pub existential_deposit: String,
    /// Faucet balance, in wei, below which `faucet_low` is raised (`REQ-FC-4`).
    pub faucet_low_balance: U256,
    pub block_offset_from_head: u64,
    pub poll_interval: u64,
    pub get_logs_max_retries: u32,
    pub get_logs_delay_ms: u64,
    pub catch_up_chunk_size: u64,
    pub block_fetch_concurrency: u64,
    pub min_deposits: MinDepositSettings,
    /// Lowercased `0x`-prefixed ERC20 contract addresses permitted for detection and sweep.
    pub allowed_token_addresses: HashSet<String>,
    /// Lowercased token contract → lowercased sweep destination. Empty means
    /// every ERC20 uses `treasury_address`.
    pub token_treasuries: HashMap<String, String>,
    /// Lowercased token contract -> table-form sweep target.
    pub token_targets: HashMap<String, SweepTarget>,
    /// Held clients (amendment 0010), the same on every network but for
    /// their destinations.
    pub clients: Vec<HeldClient>,
}

impl ChainConfig {
    /// The client a registration belongs to, by its webhook URL (`REQ-CL-1`).
    pub fn held_client(&self, registration_url: &str) -> Option<&HeldClient> {
        self.clients
            .iter()
            .find(|c| c.url.matches(registration_url))
    }

    /// Returns true when the allowlist is empty (tests only) or contains the normalized address.
    pub fn is_token_allowed(&self, token_address: &str) -> bool {
        self.allowed_token_addresses.is_empty()
            || self
                .allowed_token_addresses
                .contains(&normalize_token_address(token_address))
    }

    /// Sweep destination for an ERC20 deposit. Native ETH always uses
    /// `treasury_address` and is not looked up here.
    pub fn treasury_for_token(&self, token_address: &str) -> &str {
        self.token_treasuries
            .get(&normalize_token_address(token_address))
            .map(String::as_str)
            .unwrap_or(self.treasury_address.as_str())
    }

    /// The sweep target for a token: its `token_targets` table, else its
    /// `token_treasuries` address, else the network default (REQ-SW-2, REQ-SW-6).
    pub fn target_for_token(&self, token_address: &str) -> SweepTarget {
        let token = normalize_token_address(token_address);
        if let Some(target) = self.token_targets.get(&token) {
            return target.clone();
        }
        SweepTarget::plain(normalize_token_address(self.treasury_for_token(&token)))
    }

    /// The sweep target for a token's deposit made by one registration
    /// (`REQ-SW-2`, `REQ-SW-19`): `target_for_token`, then, for a `cctp_burn`
    /// target, its client list decides between it and its `others`.
    pub fn target_for_registration(
        &self,
        token_address: &str,
        registration_url: &str,
    ) -> SweepTarget {
        self.target_for_token(token_address)
            .route_for(registration_url)
            .clone()
    }

    /// Stable lines describing native + per-token sweep destinations, for boot logs.
    pub fn sweep_route_log_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(1 + self.allowed_token_addresses.len());
        lines.push(format!("native -> {}", self.treasury_address));
        let mut tokens: Vec<&String> = self.allowed_token_addresses.iter().collect();
        tokens.sort();
        for token in tokens {
            if let Some(target) = self.token_targets.get(token) {
                let mut line = match (&target.kind, &target.address) {
                    (TargetKind::Hold, _) => format!("{token} -> hold (token_targets)"),
                    (TargetKind::CctpBurn, _) => match &target.cctp {
                        Some(c) => format!(
                            "{token} -> cctp_burn to {} {} (token_targets; {} client(s); others: {})",
                            c.destination,
                            c.mint_recipient.to_string().to_lowercase(),
                            c.clients.len(),
                            if c.others.kind == TargetKind::Hold { "hold" } else { "transfer" },
                        ),
                        None => format!("{token} -> cctp_burn (token_targets)"),
                    },
                    (TargetKind::Transfer, address) => format!(
                        "{token} -> {} (token_targets)",
                        address.as_deref().unwrap_or("")
                    ),
                };
                if let Some(min) = target.min {
                    line.push_str(&format!(" min={min}"));
                }
                if let Some(max) = target.max {
                    line.push_str(&format!(" max={max}"));
                }
                if target.admits_only {
                    line.push_str(" admits_only");
                }
                if target.per_sender {
                    line.push_str(" per_sender");
                }
                if target.per_transfer {
                    line.push_str(" per_transfer");
                }
                lines.push(line);
                continue;
            }
            let dest = self.treasury_for_token(token);
            let via = if self.token_treasuries.contains_key(token) {
                "token_treasuries"
            } else {
                "default"
            };
            lines.push(format!("{token} -> {dest} ({via})"));
        }
        for c in &self.clients {
            let destinations: usize = c.destinations.values().map(Vec::len).sum();
            lines.push(format!(
                "client {} {} -> held (REQ-CL-4); {} destination(s), {} hold_sender(s)",
                c.name,
                c.url,
                destinations,
                c.hold_senders.len()
            ));
        }
        lines
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,
    pub mnemonic: String,
    pub faucet_mnemonic: String,
    pub port: u16,
    /// Optional JWT token for webhook authorization
    pub webhook_jwt_token: Option<String>,
    pub webhook_max_retries: u32,
    pub webhook_retry_delay_ms: u64,
    pub webhook_retry_poll_interval_secs: u64,
    pub webhook_retry_batch_size: u32,
    pub webhook_lease_seconds: u64,
    /// Default chain name for the redb→SQLite importer only (`LEGACY_CHAIN`, default: `polygon`).
    pub legacy_chain: String,
    /// Max concurrent SQLite read-pool connections (`DB_READ_POOL_SIZE`, default 20).
    /// Shared by every chain's monitor/sweeper/webhook-retry loop plus inbound
    /// registrations, so this should scale with the number of configured chains.
    pub db_read_pool_size: u32,
    pub chains: Vec<ChainConfig>,
    /// Client name -> HMAC secret, read from each client's `secret_env` at
    /// startup (`REQ-CL-2`). Never logged.
    pub client_secrets: HashMap<String, ClientSecret>,
}

/// A client's HMAC secret. Its `Debug` never prints it (`REQ-CL-2`).
#[derive(Clone, PartialEq, Eq)]
pub struct ClientSecret(pub Vec<u8>);

impl std::fmt::Debug for ClientSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClientSecret(..)")
    }
}

/// Reads each client's secret from the variable its `secret_env` names; an
/// unset or empty variable fails the load (`REQ-CL-2`).
pub fn read_client_secrets(
    chains: &[ChainConfig],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<HashMap<String, ClientSecret>> {
    let mut out = HashMap::new();
    for c in chains.first().map(|c| c.clients.as_slice()).unwrap_or(&[]) {
        let value = lookup(&c.secret_env).unwrap_or_default();
        if value.is_empty() {
            bail!(
                "clients.{}: the environment variable {} is unset or empty (REQ-CL-2)",
                c.name,
                c.secret_env
            );
        }
        out.insert(c.name.clone(), ClientSecret(value.into_bytes()));
    }
    Ok(out)
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::load_env(true)
    }

    /// Like `from_env`, but for offline tools that never sign (the gap scan):
    /// `MNEMONIC` and `FAUCET_MNEMONIC` are not read, and are left empty. The
    /// faucet address comes from each chain's `faucet_address` in chains.toml.
    pub fn from_env_without_mnemonics() -> Result<Self> {
        Self::load_env(false)
    }

    fn load_env(require_mnemonics: bool) -> Result<Self> {
        dotenv().ok();

        let database_url =
            env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite:wallet.db".to_string());

        let (mnemonic, faucet_mnemonic) = if require_mnemonics {
            (
                env::var("MNEMONIC").context("MNEMONIC must be set")?,
                env::var("FAUCET_MNEMONIC").context("FAUCET_MNEMONIC must be set")?,
            )
        } else {
            (String::new(), String::new())
        };
        let port = env::var("PORT")
            .unwrap_or_else(|_| "3000".to_string())
            .parse()?;
        let webhook_jwt_token = env::var("WEBHOOK_JWT_TOKEN").ok();
        let webhook_max_retries = env_u32("WEBHOOK_MAX_RETRIES", 5);
        let webhook_retry_delay_ms = env_u64("WEBHOOK_RETRY_DELAY_MS", 1000);
        let webhook_retry_poll_interval_secs = env_u64("WEBHOOK_RETRY_POLL_INTERVAL", 30);
        let webhook_retry_batch_size = env_u32("WEBHOOK_RETRY_BATCH_SIZE", 50);
        let webhook_lease_seconds = env_u64("WEBHOOK_LEASE_SECONDS", 60);
        let legacy_chain = env::var("LEGACY_CHAIN").unwrap_or_else(|_| "polygon".to_string());
        let db_read_pool_size = env_u32("DB_READ_POOL_SIZE", 20);

        let chains_config_path =
            env::var("CHAINS_CONFIG").unwrap_or_else(|_| "chains.toml".to_string());
        let chains = load_chains_from_file(&chains_config_path)?;
        // The offline gap scan serves no client, so it needs no secret.
        let client_secrets = if require_mnemonics {
            read_client_secrets(&chains, |k| env::var(k).ok())?
        } else {
            HashMap::new()
        };

        Ok(Self {
            database_url,
            mnemonic,
            faucet_mnemonic,
            port,
            webhook_jwt_token,
            webhook_max_retries,
            webhook_retry_delay_ms,
            webhook_retry_poll_interval_secs,
            webhook_retry_batch_size,
            webhook_lease_seconds,
            legacy_chain,
            db_read_pool_size,
            chains,
            client_secrets,
        })
    }

    pub fn chain(&self, name: &str) -> Option<&ChainConfig> {
        self.chains.iter().find(|c| c.name == name)
    }

    /// Address derived from `FAUCET_MNEMONIC` at index 0 (same on all EVM chains).
    pub fn derived_faucet_address(&self) -> Result<String> {
        use crate::wallet::Wallet;
        Ok(Wallet::new(self.faucet_mnemonic.clone())
            .derive_address(0)?
            .to_string())
    }
}

pub fn load_chains_from_file(path: impl AsRef<Path>) -> Result<Vec<ChainConfig>> {
    let content = fs::read_to_string(path.as_ref())
        .with_context(|| format!("Failed to read chains config: {:?}", path.as_ref()))?;
    parse_chains_toml(&content)
}

pub fn parse_chains_toml(content: &str) -> Result<Vec<ChainConfig>> {
    let file: ChainsFile =
        toml::from_str(content).context("Failed to parse chains.toml as TOML")?;
    let ChainsFile {
        chains: raw_chains,
        clients: raw_clients,
    } = file;

    if raw_chains.is_empty() {
        bail!("chains.toml must define at least one [[chains]] entry");
    }

    let mut names = HashSet::new();
    let mut chains = Vec::with_capacity(raw_chains.len());

    for raw in raw_chains {
        validate_chain_name(&raw.name)?;

        if !names.insert(raw.name.clone()) {
            bail!("Duplicate chain name in chains.toml: {}", raw.name);
        }

        if raw.allowed_token_addresses.is_empty() {
            bail!(
                "Chain '{}' must define at least one allowed_token_addresses entry",
                raw.name
            );
        }

        let allowed_token_addresses: HashSet<String> = raw
            .allowed_token_addresses
            .iter()
            .map(|a| normalize_token_address(a))
            .collect();

        let min_deposit_default = parse_u256_str(
            raw.min_deposit_default.as_deref().unwrap_or("0"),
            &format!("chains.{}.min_deposit_default", raw.name),
        )?;
        let min_deposit_native = parse_u256_str(
            raw.min_deposit_native.as_deref().unwrap_or("0"),
            &format!("chains.{}.min_deposit_native", raw.name),
        )?;

        let mut per_token = HashMap::new();
        for (address, amount_str) in &raw.min_deposits {
            let amount = parse_u256_str(
                amount_str,
                &format!("chains.{}.min_deposits[{}]", raw.name, address),
            )?;
            per_token.insert(normalize_token_address(address), amount);
        }

        let mut token_treasuries = HashMap::new();
        for (token, dest) in &raw.token_treasuries {
            let token_norm = normalize_token_address(token);
            if !allowed_token_addresses.contains(&token_norm) {
                bail!(
                    "Chain '{}': token_treasuries key '{}' is not in allowed_token_addresses",
                    raw.name,
                    token
                );
            }
            let dest_trimmed = dest.trim();
            Address::from_str(dest_trimmed).with_context(|| {
                format!(
                    "Chain '{}': invalid token_treasuries[{}] destination: {dest}",
                    raw.name, token
                )
            })?;
            token_treasuries.insert(token_norm, normalize_token_address(dest_trimmed));
        }

        let mut token_targets = HashMap::new();
        for (token, table) in &raw.token_targets {
            let token_norm = normalize_token_address(token);
            let field = format!("Chain '{}': token_targets[{}]", raw.name, token);
            if !allowed_token_addresses.contains(&token_norm) {
                bail!("{field} is not in allowed_token_addresses");
            }
            if token_treasuries.contains_key(&token_norm) {
                bail!("{field} is also listed in token_treasuries; use one or the other");
            }
            let detection_min = per_token
                .get(&token_norm)
                .copied()
                .unwrap_or(min_deposit_default);
            let target = build_target(&field, table, detection_min, false)?;
            token_targets.insert(token_norm, target);
        }
        check_admits_only(
            &raw.name,
            &raw.treasury_address,
            &allowed_token_addresses,
            &token_treasuries,
            &token_targets,
        )?;

        let mut rpc_urls: Vec<String> = Vec::new();
        for u in raw.rpc_url.iter().chain(raw.rpc_urls.iter()) {
            let u = u.trim().to_string();
            if !u.is_empty() && !rpc_urls.contains(&u) {
                rpc_urls.push(u);
            }
        }
        if rpc_urls.is_empty() {
            return Err(anyhow::anyhow!(
                "chain '{}': set rpc_url or rpc_urls",
                raw.name
            ));
        }
        // Endpoints in a pool can sit at different heights: the head comes from
        // one, the blocks and logs from another. The offset keeps what is read
        // behind what every endpoint has.
        if rpc_urls.len() > 1 && raw.block_offset_from_head < MIN_POOL_BLOCK_OFFSET {
            return Err(anyhow::anyhow!(
                "chain '{}': {} RPC endpoints are configured, so block_offset_from_head must be at least {} (it is {}): endpoints lag one another, and a block read from a lagging endpoint can come back missing or with empty logs",
                raw.name,
                rpc_urls.len(),
                MIN_POOL_BLOCK_OFFSET,
                raw.block_offset_from_head
            ));
        }
        // REQ-SW-16/17: the sender check reads on two of the network's endpoints.
        let mut cctp_tokens: Vec<&String> = token_targets
            .iter()
            .filter(|(_, t)| t.kind == TargetKind::CctpBurn)
            .map(|(k, _)| k)
            .collect();
        cctp_tokens.sort();
        if let Some(token) = cctp_tokens.first() {
            if rpc_urls.len() < 2 {
                bail!(
                    "Chain '{}': token_targets[{token}] is a cctp_burn target, so the network needs at \
                     least two RPC endpoints (rpc_url and rpc_urls) for the sender check (REQ-SW-17); it has {}",
                    raw.name,
                    rpc_urls.len()
                );
            }
        }
        let faucet_low_balance = resolve_faucet_low_balance(
            &raw.name,
            raw.faucet_low_balance.as_deref(),
            &raw.existential_deposit,
        )?;
        chains.push(ChainConfig {
            name: raw.name,
            chain_id: raw.chain_id,
            rpc_url: rpc_urls[0].clone(),
            rpc_urls,
            treasury_address: raw.treasury_address,
            faucet_address: raw.faucet_address,
            existential_deposit: raw.existential_deposit,
            faucet_low_balance,
            block_offset_from_head: raw.block_offset_from_head,
            poll_interval: raw.poll_interval,
            get_logs_max_retries: raw.get_logs_max_retries,
            get_logs_delay_ms: raw.get_logs_delay_ms,
            catch_up_chunk_size: raw.catch_up_chunk_size,
            block_fetch_concurrency: raw.block_fetch_concurrency,
            min_deposits: MinDepositSettings {
                per_token,
                default: min_deposit_default,
                native: min_deposit_native,
            },
            allowed_token_addresses,
            token_treasuries,
            token_targets,
            clients: Vec::new(),
        });
    }

    check_cctp_destinations(&chains)?;
    attach_clients(&mut chains, &raw_clients)?;
    Ok(chains)
}

/// Validates the `[clients.*]` tables and gives each network its view of them
/// (`REQ-CL-1`, `REQ-CL-3`). Secrets are read in `Config::load_env`.
fn attach_clients(
    chains: &mut [ChainConfig],
    raw: &std::collections::BTreeMap<String, ClientRaw>,
) -> Result<()> {
    let parse_address = |field: &str, s: &str| -> Result<Address> {
        let t = s.trim();
        if t.len() != 42 || !t.starts_with("0x") {
            bail!("{field}: {s} is not a 20-byte 0x address");
        }
        Address::from_str(t).with_context(|| format!("{field}: {s} is not an address"))
    };
    let mut urls: Vec<(String, ClientUrl)> = Vec::new();
    for (name, c) in raw {
        let field = format!("clients.{name}");
        if name.is_empty()
            || name.len() > 32
            || !name
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
        {
            bail!("{field}: a client name matches [a-z0-9_-]{{1,32}}");
        }
        let url = ClientUrl::parse_config(&c.url).with_context(|| format!("{field}.url"))?;
        if let Some((other, _)) = urls.iter().find(|(_, u)| *u == url) {
            bail!("{field}.url is also clients.{other}.url (REQ-CL-1)");
        }
        for chain in chains.iter() {
            for (token, target) in &chain.token_targets {
                if target
                    .cctp
                    .as_ref()
                    .is_some_and(|cc| cc.clients.contains(&url))
                {
                    bail!(
                        "{field}.url is also a client of chain '{}' token_targets[{token}] (REQ-CL-1)",
                        chain.name
                    );
                }
            }
        }
        urls.push((name.clone(), url.clone()));
        if c.secret_env.trim().is_empty() {
            bail!("{field}.secret_env is required (REQ-CL-2)");
        }
        let mut hold_senders = Vec::with_capacity(c.hold_senders.len());
        for s in &c.hold_senders {
            hold_senders.push(parse_address(&format!("{field}.hold_senders"), s)?);
        }
        for network in c.destinations.keys() {
            if !chains.iter().any(|ch| &ch.name == network) {
                bail!("{field}.destinations.{network} is not a configured network (REQ-CL-3)");
            }
        }
        for chain in chains.iter_mut() {
            let mut destinations: HashMap<String, Vec<Address>> = HashMap::new();
            if let Some(tokens) = c.destinations.get(&chain.name) {
                for (token, list) in tokens {
                    let token_norm = normalize_token_address(token);
                    let dfield = format!("{field}.destinations.{}[{token}]", chain.name);
                    if !chain.allowed_token_addresses.contains(&token_norm) {
                        bail!("{dfield}: the token is not in allowed_token_addresses (REQ-CL-3)");
                    }
                    let mut parsed = Vec::with_capacity(list.len());
                    for d in list {
                        let a = parse_address(&dfield, d)?;
                        // REQ-SW-8: a destination admits its token.
                        let a_norm = a.to_string().to_lowercase();
                        for (other, t) in &chain.token_targets {
                            if t.admits_only
                                && *other != token_norm
                                && t.address.as_deref() == Some(a_norm.as_str())
                            {
                                bail!(
                                    "{dfield}: {d} admits only token {other} (REQ-SW-8, REQ-CL-3)"
                                );
                            }
                        }
                        if !parsed.contains(&a) {
                            parsed.push(a);
                        }
                    }
                    destinations.insert(token_norm, parsed);
                }
            }
            chain.clients.push(HeldClient {
                name: name.clone(),
                url: url.clone(),
                secret_env: c.secret_env.trim().to_string(),
                hold_senders: hold_senders.clone(),
                destinations,
            });
        }
    }
    Ok(())
}

/// One token target, as written, validated (`REQ-SW-6` to `REQ-SW-8`,
/// `REQ-SW-15`, `REQ-SW-16`, `REQ-SW-19`). `is_others` marks the table under a
/// `cctp_burn` target's `others`, which cannot itself be `cctp_burn`.
fn build_target(
    field: &str,
    table: &TokenTargetRaw,
    detection_min: U256,
    is_others: bool,
) -> Result<SweepTarget> {
    let min = table
        .min
        .as_deref()
        .map(|v| parse_u256_str(v, &format!("{field}.min")))
        .transpose()?;
    let max = table
        .max
        .as_deref()
        .map(|v| parse_u256_str(v, &format!("{field}.max")))
        .transpose()?;
    if table.kind != TargetKind::CctpBurn {
        let keys = table.cctp_keys_set();
        if !keys.is_empty() {
            bail!(
                "{field}: {} only for kind \"cctp_burn\"",
                keys.iter()
                    .map(|k| format!("`{k}` is"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    if table.kind == TargetKind::CctpBurn && is_others {
        bail!("{field}: `others` cannot be a cctp_burn target (REQ-SW-19)");
    }
    if table.per_transfer && table.per_sender {
        bail!("{field}: per_transfer and per_sender cannot both be set (per_transfer is the stricter)");
    }
    if table.per_transfer {
        // Every stored deposit must be sweepable alone: none may be
        // below the target's minimum (REQ-DT-4 skips what is below the
        // detection minimum, so only that is ever stored).
        // The even split of a deposit above `max` has parts of at least
        // (max + 1) / 2, so none falls below `min` only if 2 * min <= max + 1.
        if let (Some(min), Some(max)) = (min, max) {
            if min + min > max + U256::from(1u8) {
                bail!(
                    "{field}: per_transfer splits a deposit above max ({max}) evenly, so \
                     min ({min}) must be at most (max + 1) / 2, or a part could fall below it"
                );
            }
        }
        if let Some(min) = min {
            if min > detection_min {
                bail!(
                    "{field}: per_transfer needs min ({min}) at or below the token's detection \
                     minimum ({detection_min}; min_deposits or min_deposit_default), or a \
                     deposit could be stored that can never be swept alone"
                );
            }
        }
    }
    let (notify_url, notify_token_env) = match (&table.notify_url, &table.notify_token_env) {
        (None, None) => (None, None),
        (Some(url), env) => {
            let url = url.trim();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                bail!("{field}.notify_url must be an http(s) URL");
            }
            let Some(env) = env.as_deref().map(str::trim).filter(|e| !e.is_empty()) else {
                bail!("{field}: notify_url needs notify_token_env, the name of the variable holding its bearer token");
            };
            // Startup fails rather than deliver unauthenticated.
            if std::env::var(env)
                .map(|v| v.trim().is_empty())
                .unwrap_or(true)
            {
                bail!("{field}: notify_url is set but the environment variable {env} is empty or unset");
            }
            (Some(url.to_string()), Some(env.to_string()))
        }
        (None, Some(_)) => bail!("{field}: notify_token_env without notify_url"),
    };
    if max == Some(U256::ZERO) {
        bail!("{field}.max must be greater than zero");
    }
    if let (Some(min), Some(max)) = (min, max) {
        if min > max {
            bail!("{field}: min ({min}) is greater than max ({max})");
        }
    }
    let mut cctp = None;
    let address = match table.kind {
        TargetKind::Transfer => {
            let Some(address) = table.address.as_deref() else {
                bail!("{field}: kind \"transfer\" requires an address");
            };
            let address = address.trim();
            Address::from_str(address)
                .with_context(|| format!("{field}: invalid address: {address}"))?;
            Some(normalize_token_address(address))
        }
        TargetKind::Hold => {
            if table.address.is_some()
                || table.min.is_some()
                || table.max.is_some()
                || table.admits_only
                || table.per_sender
                || table.per_transfer
                || table.notify_url.is_some()
            {
                bail!(
                    "{field}: kind \"hold\" takes no address, bounds or flags; \
                     set a transfer target to release held deposits"
                );
            }
            None
        }
        TargetKind::CctpBurn => {
            if table.address.is_some() {
                bail!("{field}: kind \"cctp_burn\" takes no address; the mint pays mint_recipient");
            }
            if table.per_sender {
                bail!("{field}: kind \"cctp_burn\" is per_transfer, not per_sender (REQ-SW-6)");
            }
            if !table.per_transfer {
                bail!("{field}: kind \"cctp_burn\" requires per_transfer = true (REQ-SW-6, REQ-SW-15)");
            }
            if max.is_none() {
                bail!("{field}.max is required for kind \"cctp_burn\" (REQ-SW-6)");
            }
            cctp = Some(build_cctp(field, table, detection_min)?);
            None
        }
    };
    Ok(SweepTarget {
        kind: table.kind,
        address,
        min,
        max,
        admits_only: table.admits_only,
        per_sender: table.per_sender,
        per_transfer: table.per_transfer,
        notify_url,
        notify_token_env,
        cctp,
    })
}

fn required<'a>(field: &str, key: &str, value: &'a Option<String>) -> Result<&'a str> {
    match value.as_deref().map(str::trim) {
        Some(v) if !v.is_empty() => Ok(v),
        _ => bail!("{field}.{key} is required for kind \"cctp_burn\" (REQ-SW-16)"),
    }
}

fn required_address(field: &str, key: &str, value: &Option<String>) -> Result<Address> {
    let v = required(field, key, value)?;
    let address =
        Address::from_str(v).with_context(|| format!("{field}.{key}: invalid address: {v}"))?;
    if address == Address::ZERO {
        bail!("{field}.{key} must not be the zero address");
    }
    Ok(address)
}

/// The keys of a `cctp_burn` table (`REQ-SW-16`, `REQ-SW-19`); the checks that
/// need only this table. What needs other chains runs in
/// `check_cctp_destinations`.
fn build_cctp(field: &str, table: &TokenTargetRaw, detection_min: U256) -> Result<CctpBurnTarget> {
    let token_messenger = required_address(field, "token_messenger", &table.token_messenger)?;
    let message_transmitter =
        required_address(field, "message_transmitter", &table.message_transmitter)?;
    let destination = required(field, "destination", &table.destination)?.to_string();
    let destination_token = required_address(field, "destination_token", &table.destination_token)?;
    let mint_recipient = required_address(field, "mint_recipient", &table.mint_recipient)?;
    let Some(source_domain) = table.source_domain else {
        bail!("{field}.source_domain is required for kind \"cctp_burn\" (REQ-SW-16)");
    };
    let Some(destination_domain) = table.destination_domain else {
        bail!("{field}.destination_domain is required for kind \"cctp_burn\" (REQ-SW-16)");
    };
    if source_domain == destination_domain {
        bail!("{field}: source_domain and destination_domain are both {source_domain}");
    }
    let attestation_url = required(field, "attestation_url", &table.attestation_url)?;
    if !(attestation_url.starts_with("https://") || attestation_url.starts_with("http://"))
        || url::Url::parse(attestation_url).is_err()
    {
        bail!("{field}.attestation_url must be an http(s) URL");
    }
    let attestation_url = attestation_url.trim_end_matches('/').to_string();
    let min_finality_threshold = table
        .min_finality_threshold
        .unwrap_or(CCTP_STANDARD_FINALITY);
    // Only standard transfers with a zero maximum fee are built (amendment 0008 A1).
    if min_finality_threshold < CCTP_STANDARD_FINALITY {
        bail!(
            "{field}.min_finality_threshold is {min_finality_threshold}: only standard transfers \
             ({CCTP_STANDARD_FINALITY}) are built"
        );
    }
    let max_fee = parse_u256_str(
        table.max_fee.as_deref().unwrap_or("0"),
        &format!("{field}.max_fee"),
    )?;
    if !max_fee.is_zero() {
        bail!("{field}.max_fee must be 0: only standard transfers with no fee are built");
    }
    let Some(raw_clients) = table.clients.as_ref().filter(|c| !c.is_empty()) else {
        bail!("{field}.clients is required and must not be empty (REQ-SW-19)");
    };
    let mut clients: Vec<ClientUrl> = Vec::with_capacity(raw_clients.len());
    for raw in raw_clients {
        let client = ClientUrl::parse_config(raw)
            .with_context(|| format!("{field}.clients: invalid entry"))?;
        if clients.contains(&client) {
            bail!("{field}.clients lists {client} twice");
        }
        clients.push(client);
    }
    let others = match &table.others {
        None => bail!(
            "{field}.others is required (REQ-SW-19): \"hold\", or a target table that is not cctp_burn"
        ),
        Some(OthersRaw::Keyword(k)) if k == "hold" => SweepTarget::hold(),
        Some(OthersRaw::Keyword(k)) => bail!(
            "{field}.others is \"{k}\": use \"hold\" or a target table that is not cctp_burn"
        ),
        Some(OthersRaw::Table(t)) => {
            build_target(&format!("{field}.others"), t, detection_min, true)?
        }
    };
    Ok(CctpBurnTarget {
        token_messenger,
        message_transmitter,
        destination,
        destination_token,
        source_domain,
        destination_domain,
        mint_recipient,
        attestation_url,
        min_finality_threshold,
        max_fee,
        clients,
        others: Box::new(others),
    })
}

/// `REQ-SW-16` at load, the checks that read other networks: the destination
/// is a configured network, and when it configures the mint recipient as the
/// target for the destination token, the `cctp_burn` target admits only the
/// token and its bounds lie within that target's.
fn check_cctp_destinations(chains: &[ChainConfig]) -> Result<()> {
    for chain in chains {
        let mut tokens: Vec<&String> = chain.token_targets.keys().collect();
        tokens.sort();
        for token in tokens {
            let target = &chain.token_targets[token];
            let Some(cctp) = target.cctp.as_ref() else {
                continue;
            };
            let field = format!("Chain '{}': token_targets[{token}]", chain.name);
            if cctp.destination == chain.name {
                bail!("{field}.destination is this network; it must be another configured network");
            }
            let Some(dest) = chains.iter().find(|c| c.name == cctp.destination) else {
                bail!(
                    "{field}.destination '{}' is not a configured network",
                    cctp.destination
                );
            };
            let dest_token = normalize_token_address(&cctp.destination_token.to_string());
            let recipient = normalize_token_address(&cctp.mint_recipient.to_string());
            let reserve = dest
                .token_targets
                .get(&dest_token)
                .filter(|t| t.address.as_deref() == Some(recipient.as_str()));
            let reserve_via_treasury = dest.token_treasuries.get(&dest_token).map(String::as_str)
                == Some(recipient.as_str())
                || (!dest.token_targets.contains_key(&dest_token)
                    && !dest.token_treasuries.contains_key(&dest_token)
                    && normalize_token_address(&dest.treasury_address) == recipient);
            if reserve.is_none() && !reserve_via_treasury {
                continue;
            }
            if !target.admits_only {
                bail!(
                    "{field}: the mint recipient is also a configured target of '{}' for the \
                     destination token, so this cctp_burn target must set admits_only = true (REQ-SW-16)",
                    dest.name
                );
            }
            let Some(reserve) = reserve else {
                // A plain address has no bounds.
                continue;
            };
            let (min, max) = (target.min.unwrap_or(U256::ZERO), target.max);
            if let Some(reserve_min) = reserve.min {
                if min < reserve_min {
                    bail!(
                        "{field}.min ({min}) is below the reserve target's min ({reserve_min}) on '{}' (REQ-SW-16)",
                        dest.name
                    );
                }
            }
            if let Some(reserve_max) = reserve.max {
                match max {
                    Some(max) if max <= reserve_max => {}
                    _ => bail!(
                        "{field}.max is above the reserve target's max ({reserve_max}) on '{}' (REQ-SW-16)",
                        dest.name
                    ),
                }
            }
        }
    }
    Ok(())
}

/// REQ-SW-8: a target that admits only one token must not receive anything
/// else. The native coin and every token without a target of its own go to the
/// network default target, so that address cannot be an `admits_only` address.
fn check_admits_only(
    chain: &str,
    default_target: &str,
    allowed_tokens: &HashSet<String>,
    token_treasuries: &HashMap<String, String>,
    token_targets: &HashMap<String, SweepTarget>,
) -> Result<()> {
    let default_norm = normalize_token_address(default_target);
    // Every address a token's deposits can go to: its target, the `others`
    // target of a cctp_burn target, or else its treasury or the default. A
    // held target goes nowhere.
    let routes = |token: &str| -> Vec<String> {
        if let Some(target) = token_targets.get(token) {
            return target
                .address
                .iter()
                .chain(target.cctp.iter().filter_map(|c| c.others.address.as_ref()))
                .cloned()
                .collect();
        }
        vec![token_treasuries
            .get(token)
            .cloned()
            .unwrap_or_else(|| default_norm.clone())]
    };
    let mut tokens: Vec<&String> = token_targets.keys().collect();
    tokens.sort();
    for token in tokens {
        let target = &token_targets[token];
        let mut guarded: Vec<(String, &SweepTarget)> =
            vec![(format!("token_targets[{token}]"), target)];
        if let Some(cctp) = &target.cctp {
            guarded.push((format!("token_targets[{token}].others"), &cctp.others));
        }
        for (label, t) in guarded {
            let Some(address) = t.address.as_deref().filter(|_| t.admits_only) else {
                continue;
            };
            if default_norm == address {
                bail!(
                    "Chain '{chain}': {label} admits only that token, but address \
                     {address} is also the network default target, which the native coin and every \
                     token without a target of its own use"
                );
            }
            let mut others: Vec<&String> = allowed_tokens.iter().filter(|t| *t != token).collect();
            others.sort();
            for other in others {
                if routes(other).iter().any(|a| a == address) {
                    bail!(
                        "Chain '{chain}': {label} admits only that token, but token \
                         {other} is also routed to {address}"
                    );
                }
            }
        }
    }
    Ok(())
}

fn validate_chain_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("Chain name must not be empty");
    }
    if name.contains(':') {
        bail!("Chain name '{}' must not contain ':'", name);
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        bail!(
            "Chain name '{}' must match [a-z0-9_-]+ (lowercase alphanumeric, underscore, hyphen)",
            name
        );
    }
    Ok(())
}

fn parse_u256_str(value: &str, field: &str) -> Result<U256> {
    U256::from_str(value.trim()).with_context(|| format!("Invalid {field} value: {value}"))
}

fn env_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_u32(name: &str, default: u32) -> u32 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Parse `MIN_DEPOSITS` as comma-separated `address=rawamount` pairs.
pub fn parse_min_deposits_env(raw: String) -> Result<HashMap<String, U256>> {
    let mut map = HashMap::new();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(map);
    }

    for segment in trimmed.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }

        let Some((address, amount_str)) = segment.split_once('=') else {
            continue;
        };

        let address = address.trim().to_lowercase();
        if address.is_empty() {
            continue;
        }

        let amount = U256::from_str(amount_str.trim())
            .with_context(|| format!("Invalid MIN_DEPOSITS amount for {address}: {amount_str}"))?;
        map.insert(address, amount);
    }

    Ok(map)
}

/// Normalize an EVM address to lowercase with a `0x` prefix.
pub fn normalize_token_address(address: &str) -> String {
    let trimmed = address.trim().to_lowercase();
    if trimmed.is_empty() {
        return trimmed;
    }
    if trimmed.starts_with("0x") {
        trimmed
    } else {
        format!("0x{trimmed}")
    }
}

/// Parse `ALLOWED_TOKEN_ADDRESSES` as a comma-separated list of contract addresses.
pub fn parse_allowed_token_addresses_env(raw: String) -> Result<HashSet<String>> {
    let mut set = HashSet::new();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(set);
    }

    for segment in trimmed.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        set.insert(normalize_token_address(segment));
    }

    Ok(set)
}

/// A connection URL made safe to log: the password is replaced by `***` and the fragment is dropped. With
/// `keep_path` (a database URL) the path stays and the query keeps only `sslmode`, because the Postgres driver
/// also takes `password`, `user` and `options` as query parameters. Without it (an RPC URL) the path and query
/// are dropped as well, since providers put API keys there. A value that does not parse as a URL is not logged
/// at all. Never log `database_url` or an RPC URL without it.
pub fn redact_url(raw: &str, keep_path: bool) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return "<unparseable URL>".to_string();
    };
    if url.password().is_some() {
        let _ = url.set_password(Some("***"));
    }
    url.set_fragment(None);
    if keep_path {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| k == "sslmode")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.set_query(None);
        if !kept.is_empty() {
            url.query_pairs_mut().extend_pairs(kept);
        }
    } else {
        url.set_path("");
        url.set_query(None);
        if !url.username().is_empty() {
            let _ = url.set_username("***");
        }
    }
    url.to_string()
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn redact_url_hides_the_database_password() {
        let raw =
            "postgres://evmhot_owner:s3cr3t-Pa55@db.example.invalid:5432/evmhot?sslmode=require";
        let out = redact_url(raw, true);
        assert!(!out.contains("s3cr3t-Pa55"), "{out}");
        assert_eq!(
            out,
            "postgres://evmhot_owner:***@db.example.invalid:5432/evmhot?sslmode=require"
        );
    }

    #[test]
    fn redact_url_drops_rpc_keys_in_path_and_query() {
        let out = redact_url(
            "https://polygon-mainnet.g.alchemy.com/v2/KEY123?apikey=QK",
            false,
        );
        assert!(!out.contains("KEY123") && !out.contains("QK"), "{out}");
        assert_eq!(out, "https://polygon-mainnet.g.alchemy.com/");
        let out = redact_url("https://user:pw@rpc.example.invalid/x", false);
        assert!(!out.contains("pw") && !out.contains("user"), "{out}");
    }

    #[test]
    fn redact_url_never_echoes_an_unparseable_value() {
        assert_eq!(
            redact_url("not a url with secret", true),
            "<unparseable URL>"
        );
        assert_eq!(redact_url("/var/lib/evmhot.db", true), "<unparseable URL>");
    }

    #[test]
    fn redact_url_hides_query_and_special_character_passwords() {
        for (raw, secret) in [
            ("postgres://h/db?password=hunter2", "hunter2"),
            (
                "postgres://u:p@h/db?password=hunter2&sslmode=require",
                "hunter2",
            ),
            ("postgres://h/db?user=u&options=-c%20x%3Dy", "options"),
            ("postgresql://u:p%40ss%2Fw@h:5432/db", "p%40ss"),
            ("postgres://u:pa:ss@h/db", "pa:ss"),
        ] {
            let out = redact_url(raw, true);
            assert!(!out.contains(secret), "{raw} -> {out}");
        }
        assert_eq!(
            redact_url("postgres://u:p@h/db?password=x&sslmode=require#frag", true),
            "postgres://u:***@h/db?sslmode=require"
        );
        assert_eq!(redact_url("postgres://u@h/db", true), "postgres://u@h/db");
        assert_eq!(redact_url("sqlite:wallet.db", true), "sqlite:wallet.db");
    }

    const SAMPLE_TOML: &str = r#"
[[chains]]
name = "base"
chain_id = 8453
rpc_url = "https://base.example.com"
treasury_address = "0x1111111111111111111111111111111111111111"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"]

[[chains]]
name = "polygon"
chain_id = 137
rpc_url = "https://polygon.example.com"
treasury_address = "0x2222222222222222222222222222222222222222"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0xc2132d05d31c914a87c6611c10748aeb04b58e8f"]
min_deposit_native = "1000"
[chains.min_deposits]
"0xc2132d05d31c914a87c6611c10748aeb04b58e8f" = "10000"
"#;

    const ONE_CHAIN: &str = r#"
[[chains]]
name = "polygon"
chain_id = 137
rpc_url = "https://polygon.example.com"
treasury_address = "0x2222222222222222222222222222222222222222"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0xc2132d05d31c914a87c6611c10748aeb04b58e8f"]
existential_deposit = "1000"
"#;

    #[test]
    fn req_fc_4_faucet_low_balance_defaults_to_twenty_top_ups() {
        let chains = parse_chains_toml(ONE_CHAIN).unwrap();
        assert_eq!(
            chains[0].faucet_low_balance,
            U256::from(1000u64 * FAUCET_LOW_TOP_UPS)
        );
    }

    #[test]
    fn req_fc_4_faucet_low_balance_is_configurable() {
        let toml = format!("{ONE_CHAIN}faucet_low_balance = \"123456\"\n");
        let chains = parse_chains_toml(&toml).unwrap();
        assert_eq!(chains[0].faucet_low_balance, U256::from(123456u64));
    }

    #[test]
    fn req_fc_4_faucet_low_balance_refuses_zero_and_non_numbers() {
        for bad in ["0", "lots", "", "0x10"] {
            let toml = format!("{ONE_CHAIN}faucet_low_balance = \"{bad}\"\n");
            let err = parse_chains_toml(&toml).unwrap_err().to_string();
            assert!(err.contains("faucet_low_balance"), "{bad}: {err}");
        }
    }

    #[test]
    fn test_parse_valid_chains_toml() {
        let chains = parse_chains_toml(SAMPLE_TOML).unwrap();
        assert_eq!(chains.len(), 2);
        assert_eq!(chains[0].name, "base");
        assert_eq!(chains[0].chain_id, 8453);
        assert_eq!(chains[1].name, "polygon");
        assert_eq!(chains[1].min_deposits.native, U256::from(1000u64));
        assert!(chains[1].is_token_allowed("0xc2132d05d31c914a87c6611c10748aeb04b58e8f"));
    }

    fn chain_with(rpc_lines: &str) -> String {
        format!(
            r#"
[[chains]]
name = "polygon"
chain_id = 137
{rpc_lines}
treasury_address = "0x2222222222222222222222222222222222222222"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0xc2132d05d31c914a87c6611c10748aeb04b58e8f"]
"#
        )
    }

    /// REQ-CF-1: `rpc_urls` is a known key; `rpc_url` stays first.
    #[test]
    fn test_rpc_urls_loads_with_rpc_url_first() {
        let chains = parse_chains_toml(&chain_with(
            "rpc_url = \"https://a.example\"\nrpc_urls = [\"https://b.example\", \"https://a.example\", \"https://c.example\"]",
        ))
        .unwrap();
        assert_eq!(chains[0].rpc_url, "https://a.example");
        assert_eq!(
            chains[0].rpc_urls,
            vec![
                "https://a.example",
                "https://b.example",
                "https://c.example"
            ]
        );
    }

    #[test]
    fn test_pool_needs_a_block_offset_of_at_least_ten() {
        let pool = "rpc_url = \"https://a.example\"\nrpc_urls = [\"https://b.example\"]";
        // The default (20) is fine.
        assert!(parse_chains_toml(&chain_with(pool)).is_ok());
        let err = parse_chains_toml(&chain_with(&format!("{pool}\nblock_offset_from_head = 3")))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("block_offset_from_head") && err.contains("lag"),
            "{err}"
        );
        assert!(
            parse_chains_toml(&chain_with(&format!("{pool}\nblock_offset_from_head = 10"))).is_ok()
        );
        // One endpoint: no floor.
        assert!(parse_chains_toml(&chain_with(
            "rpc_url = \"https://a.example\"\nblock_offset_from_head = 0"
        ))
        .is_ok());
    }

    #[test]
    fn test_rpc_urls_alone_and_rpc_url_alone_load() {
        let only_list =
            parse_chains_toml(&chain_with("rpc_urls = [\"https://b.example\"]")).unwrap();
        assert_eq!(only_list[0].rpc_url, "https://b.example");
        let only_one = parse_chains_toml(&chain_with("rpc_url = \"https://a.example\"")).unwrap();
        assert_eq!(only_one[0].rpc_urls, vec!["https://a.example"]);
    }

    #[test]
    fn test_no_rpc_endpoint_is_refused_and_unknown_key_still_is() {
        assert!(parse_chains_toml(&chain_with("")).is_err());
        assert!(parse_chains_toml(&chain_with(
            "rpc_url = \"https://a.example\"\nrpc_ulrs = [\"x\"]"
        ))
        .is_err());
    }

    #[test]
    fn test_reject_empty_chains() {
        let err = parse_chains_toml("chains = []").unwrap_err();
        assert!(err.to_string().contains("at least one"));
    }

    #[test]
    fn test_reject_duplicate_chain_names() {
        let toml = r#"
[[chains]]
name = "base"
chain_id = 1
rpc_url = "http://localhost"
treasury_address = "0x1"
faucet_address = "0x2"
allowed_token_addresses = ["0xabc"]

[[chains]]
name = "base"
chain_id = 2
rpc_url = "http://localhost"
treasury_address = "0x1"
faucet_address = "0x2"
allowed_token_addresses = ["0xabc"]
"#;
        let err = parse_chains_toml(toml).unwrap_err();
        assert!(err.to_string().contains("Duplicate"));
    }

    #[test]
    fn test_reject_chain_without_tokens() {
        let toml = r#"
[[chains]]
name = "base"
chain_id = 1
rpc_url = "http://localhost"
treasury_address = "0x1"
faucet_address = "0x2"
allowed_token_addresses = []
"#;
        let err = parse_chains_toml(toml).unwrap_err();
        assert!(err.to_string().contains("allowed_token_addresses"));
    }

    #[test]
    fn test_reject_invalid_chain_name() {
        let toml = r#"
[[chains]]
name = "Base:main"
chain_id = 1
rpc_url = "http://localhost"
treasury_address = "0x1"
faucet_address = "0x2"
allowed_token_addresses = ["0xabc"]
"#;
        let err = parse_chains_toml(toml).unwrap_err();
        assert!(err.to_string().contains(':'));
    }

    #[test]
    fn test_parse_token_treasuries() {
        let toml = r#"
[[chains]]
name = "base"
chain_id = 8453
rpc_url = "http://localhost"
treasury_address = "0x1111111111111111111111111111111111111111"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = [
  "0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913",
  "0xc2132D05D31c914a87C6611C10748AEb04B58e8F",
]
[chains.token_treasuries]
"0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913" = "0xAaAaAaAaAaAaAaAaAaAaAaAaAaAaAaAaAaAaAaAa"
"#;
        let chains = parse_chains_toml(toml).unwrap();
        let chain = &chains[0];
        let usdc = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
        let usdt = "0xc2132d05d31c914a87c6611c10748aeb04b58e8f";
        assert_eq!(
            chain.treasury_for_token(usdc),
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(chain.treasury_for_token(usdt), chain.treasury_address);
        assert_eq!(
            chain.sweep_route_log_lines(),
            vec![
                "native -> 0x1111111111111111111111111111111111111111".to_string(),
                format!("{usdc} -> 0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (token_treasuries)"),
                format!("{usdt} -> {} (default)", chain.treasury_address),
            ]
        );
    }

    #[test]
    fn test_reject_token_treasuries_unknown_token() {
        let toml = r#"
[[chains]]
name = "base"
chain_id = 8453
rpc_url = "http://localhost"
treasury_address = "0x1111111111111111111111111111111111111111"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"]
[chains.token_treasuries]
"0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;
        let err = parse_chains_toml(toml).unwrap_err();
        assert!(err.to_string().contains("not in allowed_token_addresses"));
    }

    #[test]
    fn test_reject_token_treasuries_invalid_destination() {
        let toml = r#"
[[chains]]
name = "base"
chain_id = 8453
rpc_url = "http://localhost"
treasury_address = "0x1111111111111111111111111111111111111111"
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
allowed_token_addresses = ["0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"]
[chains.token_treasuries]
"0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913" = "not-an-address"
"#;
        let err = parse_chains_toml(toml).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("invalid token_treasuries") || msg.contains("not-an-address"),
            "unexpected error: {msg}"
        );
    }

    // ---- amendment 0008: cctp_burn targets (REQ-SW-16, REQ-SW-19)

    fn fixture_dir() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cctp_burn")
    }

    fn fixtures_in(dir: &Path) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "toml"))
            .map(|p| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read_to_string(&p).unwrap(),
                )
            })
            .collect();
        out.sort();
        out
    }

    const BASE_USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";

    fn valid_cctp() -> Vec<ChainConfig> {
        parse_chains_toml(&std::fs::read_to_string(fixture_dir().join("valid.toml")).unwrap())
            .unwrap()
    }

    #[test]
    fn req_sw_16_valid_examples_load() {
        let valid: Vec<_> = fixtures_in(&fixture_dir())
            .into_iter()
            .filter(|(n, _)| n.starts_with("valid"))
            .collect();
        assert!(valid.len() >= 2);
        for (name, content) in valid {
            let chains = parse_chains_toml(&content).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            let target = &chains[0].token_targets[BASE_USDC];
            assert_eq!(target.kind, TargetKind::CctpBurn, "{name}");
            assert!(target.per_transfer && target.max.is_some(), "{name}");
            assert!(target.address.is_none(), "{name}");
        }
    }

    #[test]
    fn req_sw_16_valid_example_keys() {
        let chains = valid_cctp();
        let target = &chains[0].token_targets[BASE_USDC];
        let c = target.cctp.as_ref().unwrap();
        assert_eq!(c.destination, "polygon");
        assert_eq!((c.source_domain, c.destination_domain), (6, 7));
        assert_eq!(c.min_finality_threshold, CCTP_STANDARD_FINALITY);
        assert_eq!(c.max_fee, U256::ZERO);
        assert_eq!(c.attestation_url, "https://attestation.example.invalid");
        assert_eq!(c.clients.len(), 1);
        assert_eq!(c.others.kind, TargetKind::Hold);
        assert_eq!(
            c.token_messenger,
            Address::from_str("0x28b5a0e9C621a5BadaA536219b3a228C8168cf5d").unwrap()
        );
    }

    /// Every `.invalid` example is refused, and the refusal names what the
    /// example's first line says it should.
    #[test]
    fn req_sw_16_invalid_examples_are_refused_naming_the_field() {
        let invalid = fixtures_in(&fixture_dir().join("invalid"));
        assert!(invalid.len() >= 32, "{} examples", invalid.len());
        for (name, content) in invalid {
            let expect = content
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("# expect: "))
                .unwrap_or_else(|| panic!("{name}: first line is `# expect: <text>`"));
            let err = match parse_chains_toml(&content) {
                Ok(_) => panic!("{name}: loaded, but must be refused"),
                Err(e) => format!("{e:#}"),
            };
            assert!(
                err.contains(expect),
                "{name}: expected `{expect}` in: {err}"
            );
        }
    }

    #[test]
    fn req_sw_19_a_cctp_burn_target_is_only_reachable_through_its_token() {
        // It cannot be a network's default target: the default is
        // `treasury_address`, an address, and a table only ever applies to the
        // token that keys it. A token with no table gets the plain default.
        let chains = valid_cctp();
        let base = &chains[0];
        let other = base.target_for_token("0xdac17f958d2ee523a2206206994597c13d831ec7");
        assert_eq!(other.kind, TargetKind::Transfer);
        assert_eq!(
            other.address.as_deref(),
            Some("0x1111111111111111111111111111111111111111")
        );
        assert!(other.cctp.is_none());
        assert_eq!(base.target_for_token(BASE_USDC).kind, TargetKind::CctpBurn);
    }

    const CLIENT: &str = "https://client.example.invalid/hooks/reserve";

    #[test]
    fn req_sw_19_client_matching_normalizes_the_origin() {
        let client = ClientUrl::parse_config(CLIENT).unwrap();
        for url in [
            CLIENT,
            "HTTPS://Client.Example.INVALID/hooks/reserve",
            "https://client.example.invalid:443/hooks/reserve",
            "https://CLIENT.example.invalid:443/hooks/reserve",
            // Url::parse drops leading and trailing ASCII space, as reqwest does.
            "  https://client.example.invalid/hooks/reserve  ",
        ] {
            assert!(client.matches(url), "{url}");
        }
    }

    #[test]
    fn req_sw_19_client_matching_needs_the_exact_path() {
        let client = ClientUrl::parse_config(CLIENT).unwrap();
        for url in [
            "https://client.example.invalid/hooks/other",
            "https://client.example.invalid/hooks/reserve/",
            "https://client.example.invalid/hooks/reserve/extra",
            "https://client.example.invalid/hooks",
            "https://client.example.invalid/",
            "https://client.example.invalid",
            "https://client.example.invalid/Hooks/reserve",
            "https://client.example.invalid/hooks/reserve?x=1",
            "https://client.example.invalid/hooks/reserve?",
            "https://client.example.invalid/hooks/reserve#frag",
            // Unicode whitespace is not trimmed: it is delivered to a different path.
            "https://client.example.invalid/hooks/reserve\u{a0}",
            "\u{a0}https://client.example.invalid/hooks/reserve",
        ] {
            assert!(!client.matches(url), "{url}");
        }
    }

    #[test]
    fn req_sw_19_client_matching_needs_the_same_origin() {
        let client = ClientUrl::parse_config(CLIENT).unwrap();
        for url in [
            "http://client.example.invalid/hooks/reserve",
            "https://client.example.invalid:8443/hooks/reserve",
            "https://client.example.invalid:80/hooks/reserve",
            "https://other.example.invalid/hooks/reserve",
            "https://sub.client.example.invalid/hooks/reserve",
            "https://client.example.invalid.evil.invalid/hooks/reserve",
            "https://user:pw@client.example.invalid/hooks/reserve",
            "https://user@client.example.invalid/hooks/reserve",
            "ftp://client.example.invalid/hooks/reserve",
            "client.example.invalid/hooks/reserve",
            "",
            "not a url",
        ] {
            assert!(!client.matches(url), "{url}");
        }
    }

    #[test]
    fn req_sw_19_a_non_default_port_is_part_of_the_origin() {
        let client = ClientUrl::parse_config("http://c.example.invalid:8080/h").unwrap();
        assert_eq!(client.origin, "http://c.example.invalid:8080");
        assert!(client.matches("HTTP://C.example.invalid:8080/h"));
        assert!(!client.matches("http://c.example.invalid/h"));
        assert!(!client.matches("http://c.example.invalid:80/h"));
        let default = ClientUrl::parse_config("http://c.example.invalid:80/h").unwrap();
        assert_eq!(default.origin, "http://c.example.invalid");
        assert!(default.matches("http://c.example.invalid/h"));
    }

    #[test]
    fn req_sw_19_a_non_ascii_host_matches_its_idna_form() {
        let client = ClientUrl::parse_config("https://b\u{fc}cher.example.invalid/h").unwrap();
        assert_eq!(client.origin, "https://xn--bcher-kva.example.invalid");
        assert!(client.matches("https://xn--bcher-kva.example.invalid/h"));
        assert!(client.matches("https://B\u{dc}CHER.example.invalid/h"));
    }

    #[test]
    fn req_sw_19_a_root_path_client_matches_the_root_only() {
        let client = ClientUrl::parse_config("https://c.example.invalid").unwrap();
        assert_eq!(client.path, "/");
        assert!(client.matches("https://c.example.invalid/"));
        assert!(client.matches("https://c.example.invalid"));
        assert!(!client.matches("https://c.example.invalid/a"));
    }

    #[test]
    fn req_sw_19_a_client_entry_is_refused_when_it_could_match_loosely() {
        for bad in [
            "https://c.example.invalid/a/",
            "https://c.example.invalid/a?x=1",
            "https://c.example.invalid/a?",
            "https://c.example.invalid/a#f",
            "https://c.example.invalid/a#",
            "ftp://c.example.invalid/a",
            "https://u:p@c.example.invalid/a",
            "/just/a/path",
            "",
        ] {
            assert!(ClientUrl::parse_config(bad).is_err(), "{bad}");
        }
    }

    fn cctp_with_clients(others: &str) -> SweepTarget {
        let toml = std::fs::read_to_string(fixture_dir().join("valid.toml"))
            .unwrap()
            .replace(
                "clients = [\"https://client.example.invalid/hooks/reserve\"]",
                "clients = [\"https://client.example.invalid/hooks/reserve\", \
                 \"https://client.example.invalid/hooks/other\"]",
            )
            .replace("others = \"hold\"\n", others);
        parse_chains_toml(&toml).unwrap()[0].token_targets[BASE_USDC].clone()
    }

    #[test]
    fn req_sw_19_a_listed_client_routes_to_the_cctp_burn_target() {
        let target = cctp_with_clients("others = \"hold\"\n");
        for url in [
            "https://client.example.invalid/hooks/reserve",
            "https://CLIENT.example.invalid:443/hooks/other",
        ] {
            assert!(target.serves_client(url), "{url}");
            let routed = target.route_for(url);
            assert_eq!(routed.kind, TargetKind::CctpBurn, "{url}");
            assert_eq!(routed, &target);
        }
    }

    #[test]
    fn req_sw_19_anyone_else_routes_to_others_never_the_default() {
        let target = cctp_with_clients("others = \"hold\"\n");
        for url in [
            "https://client.example.invalid/hooks/third",
            "https://client.example.invalid/hooks/reserve/",
            "https://client.example.invalid/hooks/reserve?x=1",
            "https://elsewhere.example.invalid/hooks/reserve",
            "http://client.example.invalid/hooks/reserve",
            "garbage",
            "",
        ] {
            assert!(!target.serves_client(url), "{url}");
            let routed = target.route_for(url);
            assert_eq!(routed.kind, TargetKind::Hold, "{url}");
            // The network default (treasury_address) is never the answer.
            assert_ne!(
                routed.address.as_deref(),
                Some("0x1111111111111111111111111111111111111111")
            );
        }
    }

    #[test]
    fn req_sw_19_others_may_be_a_transfer_table() {
        let toml =
            std::fs::read_to_string(fixture_dir().join("valid_two_clients_others_table.toml"))
                .unwrap();
        let chains = parse_chains_toml(&toml).unwrap();
        let target = &chains[0].token_targets[BASE_USDC];
        let routed = target.route_for("https://nobody.example.invalid/x");
        assert_eq!(routed.kind, TargetKind::Transfer);
        assert_eq!(
            routed.address.as_deref(),
            Some("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert!(target.serves_client("http://other.example.invalid:8080/h"));
        assert_eq!(
            chains[0]
                .target_for_registration(BASE_USDC, "http://other.example.invalid:8080/h")
                .kind,
            TargetKind::CctpBurn
        );
    }

    #[test]
    fn req_sw_2_a_target_that_is_not_cctp_burn_serves_everyone() {
        let chains = valid_cctp();
        // Polygon's reserve target is a plain transfer.
        let polygon = &chains[1];
        let token = "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359";
        let t = polygon.target_for_registration(token, "https://anyone.example.invalid/x");
        assert_eq!(t.kind, TargetKind::Transfer);
        // And a token with no table of its own still gets the default.
        let d = chains[0].target_for_registration(
            "0xdac17f958d2ee523a2206206994597c13d831ec7",
            "https://client.example.invalid/hooks/reserve",
        );
        assert_eq!(d.kind, TargetKind::Transfer);
        assert!(d.cctp.is_none());
    }

    #[test]
    fn req_sw_16_cctp_keys_on_other_kinds_are_refused() {
        let toml = format!(
            "{ONE_CHAIN}[chains.token_targets.\"0xc2132d05d31c914a87c6611c10748aeb04b58e8f\"]\n\
             kind = \"transfer\"\naddress = \"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n\
             destination = \"base\"\n"
        );
        let err = parse_chains_toml(&toml).unwrap_err().to_string();
        assert!(
            err.contains("`destination` is only for kind \"cctp_burn\""),
            "{err}"
        );
    }

    #[test]
    fn req_sw_16_a_destination_target_that_is_not_the_recipient_sets_no_bounds() {
        // The destination token's target pays someone else: the bounds and
        // admission checks do not apply.
        let toml = std::fs::read_to_string(fixture_dir().join("valid.toml"))
            .unwrap()
            .replace("admits_only = true\nothers", "others")
            .replace(
                "address = \"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\nadmits_only = true\nmin",
                "address = \"0xcccccccccccccccccccccccccccccccccccccccc\"\nadmits_only = true\nmin",
            );
        parse_chains_toml(&toml).unwrap();
    }
}

#[cfg(test)]
mod held_client_config_tests {
    //! Amendment 0010: `REQ-CL-1` to `REQ-CL-3`, and the exact address
    //! comparisons of `REQ-CL-5` and `REQ-CL-8`.
    use super::*;

    const TOKEN: &str = "0x3c499c542cef5e3811e1192ce70d8cc03d5c3359";
    const DEST: &str = "0x584a9e72ebc1cdba2f20233764eef08d528792ca";

    fn toml(clients: &str) -> String {
        format!(
            r#"
[[chains]]
name = "polygon"
chain_id = 137
rpc_url = "http://127.0.0.1:1"
treasury_address = "0x1111111111111111111111111111111111111111"
faucet_address = "0x2222222222222222222222222222222222222222"
existential_deposit = "1"
allowed_token_addresses = ["{TOKEN}"]
block_offset_from_head = 0
poll_interval = 1

[[chains]]
name = "base"
chain_id = 8453
rpc_url = "http://127.0.0.1:2"
treasury_address = "0x1111111111111111111111111111111111111111"
faucet_address = "0x2222222222222222222222222222222222222222"
existential_deposit = "1"
allowed_token_addresses = ["0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"]
block_offset_from_head = 0
poll_interval = 1
{clients}"#
        )
    }

    fn client(extra: &str) -> String {
        format!(
            r#"
[clients.example]
url = "https://client.example.invalid/evmhot/deposits"
secret_env = "EVMHOT_CLIENT_EXAMPLE_SECRET"
hold_senders = ["{DEST}"]
{extra}
[clients.example.destinations.polygon]
"{TOKEN}" = ["{DEST}"]
"#
        )
    }

    #[test]
    fn req_cl_1_a_client_is_parsed_onto_every_network_with_its_own_destinations() {
        let chains = parse_chains_toml(&toml(&client(""))).unwrap();
        let polygon = &chains[0];
        let base = &chains[1];
        let c = polygon
            .held_client("https://CLIENT.example.invalid:443/evmhot/deposits")
            .expect("normalized origin, exact path");
        assert_eq!(c.name, "example");
        assert!(polygon
            .held_client("https://client.example.invalid/evmhot/deposits/")
            .is_none());
        assert!(polygon
            .held_client("https://client.example.invalid/other")
            .is_none());
        assert!(c.allows_destination(TOKEN, &DEST.parse().unwrap()));
        let b = base
            .held_client("https://client.example.invalid/evmhot/deposits")
            .unwrap();
        assert!(b.destinations.is_empty(), "no destination on base");
        assert!(polygon
            .sweep_route_log_lines()
            .iter()
            .any(|l| l.starts_with("client example ")));
    }

    #[test]
    fn req_cl_1_two_clients_with_one_url_are_refused() {
        let two = format!(
            "{}\n[clients.other]\nurl = \"https://client.example.invalid/evmhot/deposits\"\nsecret_env = \"X\"\n",
            client("")
        );
        let err = parse_chains_toml(&toml(&two)).unwrap_err();
        assert!(format!("{err:#}").contains("REQ-CL-1"), "{err:#}");
    }

    #[test]
    fn req_cl_3_addresses_must_be_whole_20_byte_values() {
        for bad in [
            "0x584a…92ca",
            "0x584a9e72ebc1cdba2f20233764eef08d528792c",
            "584a9e72ebc1cdba2f20233764eef08d528792ca",
            "0x584a9e72ebc1cdba2f20233764eef08d528792cag",
        ] {
            let t = toml(
                &client("").replace(&format!("[\"{DEST}\"]\n\n"), &format!("[\"{bad}\"]\n\n")),
            );
            assert!(parse_chains_toml(&t).is_err(), "{bad}");
        }
    }

    #[test]
    fn req_cl_3_destinations_name_configured_networks_and_allowed_tokens() {
        let unknown_net =
            toml(&client("").replace("destinations.polygon", "destinations.arbitrum"));
        assert!(
            format!("{:#}", parse_chains_toml(&unknown_net).unwrap_err())
                .contains("not a configured network")
        );
        let unknown_token = toml(&client("").replace(
            &format!("\"{TOKEN}\" = "),
            "\"0x0000000000000000000000000000000000000001\" = ",
        ));
        assert!(
            format!("{:#}", parse_chains_toml(&unknown_token).unwrap_err())
                .contains("allowed_token_addresses")
        );
    }

    #[test]
    fn req_cl_3_a_destination_must_admit_its_token() {
        let mut t = toml(&client(""));
        // The destination is a polygon target that admits only another token.
        let second = "0xc2132d05d31c914a87c6611c10748aeb04b58e8f";
        t = t.replacen(
            &format!("allowed_token_addresses = [\"{TOKEN}\"]"),
            &format!("allowed_token_addresses = [\"{TOKEN}\", \"{second}\"]"),
            1,
        );
        t = t.replacen(
            "[[chains]]\nname = \"base\"",
            &format!(
                "[chains.token_targets.\"{second}\"]\nkind = \"transfer\"\naddress = \"{DEST}\"\n\
                 admits_only = true\n\n[[chains]]\nname = \"base\""
            ),
            1,
        );
        let err = parse_chains_toml(&t).unwrap_err();
        assert!(format!("{err:#}").contains("REQ-SW-8"), "{err:#}");
    }

    #[test]
    fn req_cl_2_an_unset_or_empty_secret_fails_the_load_and_debug_hides_it() {
        let chains = parse_chains_toml(&toml(&client(""))).unwrap();
        assert!(read_client_secrets(&chains, |_| None).is_err());
        assert!(read_client_secrets(&chains, |_| Some(String::new())).is_err());
        let secrets = read_client_secrets(&chains, |k| {
            (k == "EVMHOT_CLIENT_EXAMPLE_SECRET").then(|| "s3cret".to_string())
        })
        .unwrap();
        assert_eq!(secrets["example"].0, b"s3cret");
        assert!(!format!("{:?}", secrets).contains("s3cret"));
    }

    #[test]
    fn req_cl_5_req_cl_8_lookalike_addresses_never_match() {
        let chains = parse_chains_toml(&toml(&client(""))).unwrap();
        let c = chains[0]
            .held_client("https://client.example.invalid/evmhot/deposits")
            .unwrap();
        // Same first and last four hex digits.
        let lookalike = "0x584a0000000000000000000000000000000092ca";
        assert!(c.holds_sender(Some(DEST)));
        assert!(c.holds_sender(Some(&DEST.to_uppercase().replace("0X", "0x"))));
        assert!(!c.holds_sender(Some(lookalike)));
        assert!(!c.holds_sender(Some("0x584a")));
        assert!(!c.holds_sender(None));
        assert!(!c.allows_destination(TOKEN, &lookalike.parse().unwrap()));
        assert!(!c.allows_destination(
            "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913",
            &DEST.parse().unwrap()
        ));
    }
}
