// Library modules
pub mod attestation;
pub mod attestation_client;
pub mod cctp;
pub mod cctp_abi;
pub mod cctp_routes;
pub mod clients;
pub mod config;
pub mod db;
pub(crate) mod faucet;
pub mod gapscan;
mod monitor;
pub mod redb_import;
pub mod redb_store;
pub mod releases;
pub mod rpc_pool;
pub mod sqlite_import;
mod sweeper;
pub mod traits;
mod wallet;
mod webhook;

// F-005 T-005-11: read-only, against mainnet; `#[ignore]`d.
#[cfg(test)]
mod cctp_fork_tests;
#[cfg(test)]
mod e2e_tests;
// Setup hooks (reorgs, endpoint overrides, funding) wait for the tasks that use them.
#[cfg(test)]
#[allow(dead_code)]
mod fake_cctp;
#[cfg(test)]
mod fake_cctp_tests;
#[cfg(test)]
mod fake_chain;
#[cfg(test)]
mod gapscan_tests;
#[cfg(test)]
mod prop_tests;
#[cfg(test)]
mod sweep_cctp_tests;
#[cfg(test)]
mod sweep_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

use alloy::providers::RootProvider;
use alloy::transports::BoxTransport;
use config::{ChainConfig, Config};
use db::Db;
use faucet::Faucet;
use monitor::Monitor;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use sweeper::{check_relayer_mnemonics, relay_destinations, Relayer, RetryGate, Sweeper};
use traits::Service;
use wallet::Wallet;
use webhook::{WebhookDeliverer, WebhookRetryService};

/// Request structure for registering a new account
#[derive(Deserialize, Clone)]
pub struct RegisterRequest {
    pub id: String,
    pub webhook_url: String,
}

/// Response structure for account registration
#[derive(Serialize, Clone)]
pub struct RegisterResponse {
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub funding_tx: Option<String>,
}

/// Request structure for verifying a transfer
#[derive(Deserialize, Clone, Debug)]
pub struct VerifyTransferRequest {
    /// Chain name (e.g. "base", "polygon")
    pub chain: String,
    /// Transaction hash to verify
    pub tx_hash: String,
    /// Expected recipient address
    pub to_address: String,
    /// Expected amount (as string to handle large numbers)
    pub amount: String,
    /// Token type: "native" for ETH/native currency, or "erc20" for ERC20 tokens
    #[serde(default = "default_token_type")]
    pub token_type: String,
    /// Token contract address (required for ERC20)
    #[serde(default)]
    pub token_address: Option<String>,
    /// Token symbol (optional, for additional validation with ERC20)
    #[serde(default)]
    pub token_symbol: Option<String>,
}

fn default_token_type() -> String {
    "native".to_string()
}

/// Response structure for transfer verification
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum VerifyTransferResponse {
    Success {
        actual_to: String,
        actual_amount: String,
        token_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        token_symbol: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        block_number: Option<u64>,
    },
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        token_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        block_number: Option<u64>,
    },
}

/// Request to re-queue a failed deposit for sweeping.
#[derive(Deserialize, Clone, Debug)]
pub struct RetrySweepRequest {
    pub chain: String,
    pub tx_hash: String,
    /// Required for ERC20 deposits; omit for native deposits.
    #[serde(default)]
    pub log_index: Option<u64>,
}

/// Response for a sweep retry request.
#[derive(Serialize, Clone, Debug)]
pub struct RetrySweepResponse {
    pub retried: bool,
    pub token_type: String,
    /// True when the deposit was not retried because its earlier sweep had in
    /// fact landed: the sweep is now recorded and `deposit_swept` follows.
    pub settled: bool,
}

/// Request to re-queue a failed webhook delivery.
#[derive(Deserialize, Clone, Debug)]
pub struct RetryWebhookRequest {
    pub id: String,
    pub event: String,
}

/// Response for a webhook retry request.
#[derive(Serialize, Clone, Debug)]
pub struct RetryWebhookResponse {
    pub retried: bool,
    pub status: String,
}

/// Per-chain runtime context (provider + faucet).
pub struct ChainContext {
    pub cfg: ChainConfig,
    pub provider: RootProvider<BoxTransport>,
    pub faucet: Arc<Faucet>,
}

/// Core Hot Wallet Service that manages background tasks and provides account registration.
pub struct HotWalletService {
    config: Config,
    db: Db,
    wallet: Wallet,
    chains: Vec<ChainContext>,
    webhook_deliverer: Arc<WebhookDeliverer>,
}

impl HotWalletService {
    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn chain_names(&self) -> Vec<String> {
        self.chains.iter().map(|c| c.cfg.name.clone()).collect()
    }

    pub async fn health(&self) -> anyhow::Result<String> {
        // `writer_healthy()` is cheap/non-blocking on the SQLite arm (just
        // checks the writer thread's status flag) but the Postgres arm runs
        // a live `SELECT 1` through the sync client pool (decision D3) —
        // route through `spawn_blocking` so this async handler never calls
        // blocking network I/O directly on a Tokio worker thread (same
        // "runtime within a runtime" hazard as `Db::with_pool_size`).
        let db = self.db.clone();
        let healthy = tokio::task::spawn_blocking(move || db.writer_healthy())
            .await
            .unwrap_or(false);
        if !healthy {
            return Err(anyhow::anyhow!(
                "database writer is not running; writes are impossible"
            ));
        }
        let names: Vec<_> = self.chain_names();
        Ok(format!("OK (chains: {})", names.join(", ")))
    }

    /// Interactive-lane write routed through `Db::blocking` so this HTTP path
    /// never blocks a Tokio worker thread on the write queue.
    pub async fn set_block_number(&self, chain: &str, block_number: u64) -> anyhow::Result<()> {
        if self.config.chain(chain).is_none() {
            return Err(anyhow::anyhow!("Unknown chain: {chain}"));
        }
        let chain = chain.to_string();
        self.db
            .blocking(move |db| db.set_last_processed_block_priority(&chain, block_number))
            .await
    }

    /// Kept sync in signature for API-compat with existing call sites, but
    /// internally this must never be invoked directly from an async Tokio
    /// worker thread — see the `spawn_blocking` note on `health()` above.
    /// The `api.rs` handler is responsible for calling this off-runtime
    /// (via `get_block_number_async`).
    pub fn get_block_number(&self, chain: &str) -> anyhow::Result<u64> {
        if self.config.chain(chain).is_none() {
            return Err(anyhow::anyhow!("Unknown chain: {chain}"));
        }
        self.db.get_last_processed_block(chain)
    }

    pub async fn get_block_number_async(&self, chain: &str) -> anyhow::Result<u64> {
        if self.config.chain(chain).is_none() {
            return Err(anyhow::anyhow!("Unknown chain: {chain}"));
        }
        let db = self.db.clone();
        let chain = chain.to_string();
        tokio::task::spawn_blocking(move || db.get_last_processed_block(&chain))
            .await
            .map_err(|e| anyhow::anyhow!("get_block_number task panicked or was cancelled: {e}"))?
    }

    /// Interactive-lane write routed through `Db::blocking` so this HTTP path
    /// never blocks a Tokio worker thread on the write queue.
    pub async fn retry_sweep(
        &self,
        request: RetrySweepRequest,
    ) -> anyhow::Result<RetrySweepResponse> {
        if self.config.chain(&request.chain).is_none() {
            return Err(anyhow::anyhow!("Unknown chain: {}", request.chain));
        }

        let ctx = self.chain_context(&request.chain)?;
        let sweeper = Sweeper::new(
            ctx.cfg.clone(),
            Arc::clone(&self.webhook_deliverer),
            self.db.clone(),
            self.wallet.clone(),
            ctx.provider.clone(),
            Arc::clone(&ctx.faucet),
        );
        let native = request.log_index.is_none();
        let key = match request.log_index {
            Some(i) => format!("{}:{i}", request.tx_hash),
            None => request.tx_hash.clone(),
        };
        let token_type = if native { "native" } else { "erc20" }.to_string();

        // A sweep that landed after the verdict that sent the deposit to review must
        // be recorded, not swept again: read the receipts before releasing anything.
        match sweeper
            .settle_landed_before_retry(std::slice::from_ref(&key), native)
            .await?
        {
            RetryGate::Settled(tx) => {
                tracing::warn!(
                    "retry of {key} on {}: sweep {tx} had landed; recorded instead",
                    request.chain
                );
                return Ok(RetrySweepResponse {
                    retried: false,
                    token_type,
                    settled: true,
                });
            }
            RetryGate::Refused(why) => return Err(anyhow::anyhow!("cannot retry: {why}")),
            RetryGate::Clear => {}
        }

        let retried = if let Some(log_index) = request.log_index {
            self.db
                .blocking(move |db| {
                    db.retry_erc20_deposit(&request.chain, &request.tx_hash, log_index)
                })
                .await?
        } else {
            self.db
                .blocking(move |db| db.retry_native_deposit(&request.chain, &request.tx_hash))
                .await?
        };
        Ok(RetrySweepResponse {
            retried,
            token_type,
            settled: false,
        })
    }

    /// Interactive-lane write routed through `Db::blocking` so this HTTP path
    /// never blocks a Tokio worker thread on the write queue.
    /// `REQ-CL-8`: records a held client's release of one deposit.
    pub async fn client_release(
        &self,
        client: &str,
        request: releases::ReleaseRequest,
    ) -> anyhow::Result<Result<releases::ReleaseAnswer, releases::ReleaseRefusal>> {
        let config = self.config.clone();
        let client = client.to_string();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default();
        self.db
            .blocking(move |db| releases::release(db, &config, &client, &request, now))
            .await
    }

    /// `REQ-CL-7`: one page of a held client's token deposits.
    pub async fn client_deposits(
        &self,
        client: &str,
        query: clients::ListQuery,
    ) -> anyhow::Result<clients::ClientDepositsPage> {
        let config = self.config.clone();
        let client = client.to_string();
        self.db
            .blocking(move |db| clients::list_deposits(db, &config, &client, query))
            .await
    }

    pub async fn retry_webhook(
        &self,
        request: RetryWebhookRequest,
    ) -> anyhow::Result<RetryWebhookResponse> {
        let id = request.id.clone();
        let event = request.event.clone();
        let retried = self
            .db
            .blocking(move |db| db.retry_webhook_delivery(&id, &event))
            .await?;
        if !retried {
            return Err(anyhow::anyhow!(
                "No failed webhook delivery found for id={} event={}",
                request.id,
                request.event
            ));
        }
        self.webhook_deliverer.notify_worker();
        Ok(RetryWebhookResponse {
            retried: true,
            status: "pending".to_string(),
        })
    }

    pub async fn new(config: Config) -> anyhow::Result<Self> {
        // `Db::with_pool_size` is synchronous and, for the Postgres backend,
        // uses the sync `postgres` crate under the hood. That crate drives
        // its connections via an internally-owned Tokio `Runtime` and calls
        // `Runtime::block_on` on it for every request *and* on connection
        // drop/close — which panics ("Cannot start a runtime from within a
        // runtime") if called directly from a thread that already has an
        // async runtime entered, which every `main`-task call site does
        // under `#[tokio::main]`. Routing through `spawn_blocking` (a plain
        // thread-pool thread with no ambient runtime context) avoids this;
        // every other `Db` call already goes through `Db::blocking()` for
        // the same reason.
        let database_url = config.database_url.clone();
        let db_read_pool_size = config.db_read_pool_size;
        let db = tokio::task::spawn_blocking(move || {
            Db::with_pool_size(&database_url, db_read_pool_size)
        })
        .await
        .map_err(|e| anyhow::anyhow!("Db init task panicked or was cancelled: {e}"))??;

        // REQ-SW-19: a configuration that drops or edits a cctp_burn target that
        // committed deposits depend on does not start.
        let chains_for_check = config.chains.clone();
        db.blocking(move |db| crate::cctp_routes::refuse_config_change(db, &chains_for_check))
            .await?;

        // REQ-KY-2, REQ-KY-5: a relayer must not be a deposit address. Checked
        // only when a `cctp_burn` destination makes one.
        check_relayer_mnemonics(&config.chains, &config.mnemonic, &config.faucet_mnemonic)?;

        let wallet = Wallet::new(config.mnemonic.clone());

        let mut chains = Vec::with_capacity(config.chains.len());
        for chain_cfg in &config.chains {
            let provider = crate::rpc_pool::connect_provider(&chain_cfg.rpc_urls)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to connect to chain '{}' at {}: {e}",
                        chain_cfg.name,
                        crate::config::redact_url(&chain_cfg.rpc_url, false)
                    )
                })?;

            let faucet = Arc::new(Faucet::new(
                config.faucet_mnemonic.clone(),
                provider.clone(),
                &chain_cfg.existential_deposit,
            )?);

            chains.push(ChainContext {
                cfg: chain_cfg.clone(),
                provider,
                faucet,
            });
        }

        let webhook_deliverer = Arc::new(WebhookDeliverer::new(db.clone(), &config)?);

        Ok(Self {
            config,
            db,
            wallet,
            chains,
            webhook_deliverer,
        })
    }

    pub async fn start_background_services(&self) -> anyhow::Result<()> {
        if self.webhook_deliverer.delivery_paused() {
            tracing::warn!(
                "EVMHOT_ALERT kind=deliveries_paused network=- WEBHOOK_DELIVERY_PAUSED is set: every \
                 webhook and notify delivery stays pending in the outbox until it is unset and evmhot restarts"
            );
        }
        let webhook_worker = WebhookRetryService::new(Arc::clone(&self.webhook_deliverer));
        tokio::spawn(async move {
            tracing::info!("Starting Webhook retry worker");
            webhook_worker.run().await;
        });

        // REQ-SW-18: one attestation hub for every network, so a 429 from the
        // API pauses the requests of all of them (and no HTTP client is built
        // until a part first needs one).
        let attestation = attestation_client::AttestationHub::new();
        // REQ-KY-5: only a network a `cctp_burn` target names as its
        // destination gets the relayer; no other derives its key.
        let relay_on = relay_destinations(&self.config.chains);
        for ctx in &self.chains {
            for route in ctx.cfg.sweep_route_log_lines() {
                tracing::info!("[{}] Sweep routing: {route}", ctx.cfg.name);
            }
            let chain_name = ctx.cfg.name.clone();
            let monitor = Monitor::new(
                ctx.cfg.clone(),
                Arc::clone(&self.webhook_deliverer),
                self.db.clone(),
                ctx.provider.clone(),
            );
            tokio::spawn(async move {
                tracing::info!("[{chain_name}] Starting Monitor");
                monitor.run().await;
            });

            let mut sweeper = Sweeper::new(
                ctx.cfg.clone(),
                Arc::clone(&self.webhook_deliverer),
                self.db.clone(),
                self.wallet.clone(),
                ctx.provider.clone(),
                Arc::clone(&ctx.faucet),
            )
            .with_attestation(Arc::clone(&attestation));
            // REQ-SW-16, REQ-SW-18: a cctp_burn target's pre-burn reads, the head
            // recorded on each burn and the mint lookup read its destination
            // network, at that network's own detection height.
            for target in ctx.cfg.token_targets.values() {
                if let Some(cctp) = &target.cctp {
                    if let Some(dest) = self.chains.iter().find(|c| c.cfg.name == cctp.destination)
                    {
                        sweeper = sweeper.with_destination(
                            &cctp.destination,
                            dest.provider.clone(),
                            dest.cfg.block_offset_from_head,
                        );
                    }
                }
            }
            // REQ-SW-17: the sender check reads on two independent endpoints, each
            // its own provider (the pool would answer from either).
            if ctx
                .cfg
                .token_targets
                .values()
                .any(|t| t.kind == crate::config::TargetKind::CctpBurn)
            {
                let mut endpoints = Vec::with_capacity(2);
                for url in ctx.cfg.rpc_urls.iter().take(2) {
                    endpoints
                        .push(crate::rpc_pool::connect_provider(std::slice::from_ref(url)).await?);
                }
                sweeper = sweeper.with_sender_endpoints(endpoints);
            }
            if relay_on.contains(&ctx.cfg.name) {
                sweeper = sweeper
                    .with_relayer(Relayer::from_faucet_mnemonic(&self.config.faucet_mnemonic)?);
            }
            let chain_name = ctx.cfg.name.clone();
            tokio::spawn(async move {
                tracing::info!("[{chain_name}] Starting Sweeper");
                sweeper.run().await;
            });

            let faucet = Arc::clone(&ctx.faucet);
            let chain_name = ctx.cfg.name.clone();
            let floor = ctx.cfg.faucet_low_balance;
            tokio::spawn(async move {
                tracing::info!(
                    "[{chain_name}] Watching faucet balance (faucet_low below {floor} wei)"
                );
                crate::faucet::watch_balance(faucet, chain_name, floor).await;
            });
        }
        Ok(())
    }

    fn chain_context(&self, name: &str) -> anyhow::Result<&ChainContext> {
        self.chains
            .iter()
            .find(|c| c.cfg.name == name)
            .ok_or_else(|| anyhow::anyhow!("Unknown chain: {name}"))
    }

    pub async fn verify_transfer(
        &self,
        request: VerifyTransferRequest,
    ) -> anyhow::Result<VerifyTransferResponse> {
        use alloy::primitives::{Address, FixedBytes, U256};
        use std::str::FromStr;
        use tracing::info;

        info!("Verifying transfer: {:?}", request);

        let ctx = self.chain_context(&request.chain)?;

        let tx_hash: FixedBytes<32> = request
            .tx_hash
            .parse()
            .map_err(|_| anyhow::anyhow!("Invalid transaction hash format"))?;

        let expected_to = Address::from_str(&request.to_address)
            .map_err(|_| anyhow::anyhow!("Invalid to_address format"))?;
        let expected_amount = U256::from_str(&request.amount)
            .map_err(|_| anyhow::anyhow!("Invalid amount format"))?;

        let is_native = request.token_type.to_lowercase() == "native";

        if is_native {
            self.verify_native_transfer(&ctx.provider, tx_hash, expected_to, expected_amount)
                .await
        } else {
            let token_address_str = request
                .token_address
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("token_address is required for ERC20 transfers"))?;

            let token_address = Address::from_str(token_address_str)
                .map_err(|_| anyhow::anyhow!("Invalid token_address format"))?;

            self.verify_erc20_transfer(
                &ctx.provider,
                tx_hash,
                expected_to,
                expected_amount,
                token_address,
                request.token_symbol.as_deref(),
            )
            .await
        }
    }

    async fn verify_native_transfer(
        &self,
        provider: &RootProvider<BoxTransport>,
        tx_hash: alloy::primitives::FixedBytes<32>,
        expected_to: alloy::primitives::Address,
        expected_amount: alloy::primitives::U256,
    ) -> anyhow::Result<VerifyTransferResponse> {
        use alloy::providers::Provider;

        let tx = provider
            .get_transaction_by_hash(tx_hash)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Transaction not found"))?;

        let receipt = provider.get_transaction_receipt(tx_hash).await?;
        let block_number = receipt.as_ref().and_then(|r| r.block_number);

        if let Some(ref r) = receipt {
            if !r.status() {
                return Ok(VerifyTransferResponse::Error {
                    message: "Transaction failed (reverted)".to_string(),
                    token_type: Some("native".to_string()),
                    block_number,
                });
            }
        }

        let actual_to = tx.to;
        let actual_amount = tx.value;

        let to_matches = actual_to
            .map(|to| {
                to.to_string()
                    .eq_ignore_ascii_case(&expected_to.to_string())
            })
            .unwrap_or(false);
        let amount_matches = actual_amount >= expected_amount;

        if to_matches && amount_matches {
            Ok(VerifyTransferResponse::Success {
                actual_to: actual_to.map(|a| a.to_string()).unwrap_or_default(),
                actual_amount: actual_amount.to_string(),
                token_type: "native".to_string(),
                token_symbol: None,
                block_number,
            })
        } else {
            Ok(VerifyTransferResponse::Error {
                message: format!(
                    "Mismatch: to_matches={}, amount_matches={} (expected >= {})",
                    to_matches, amount_matches, expected_amount
                ),
                token_type: Some("native".to_string()),
                block_number,
            })
        }
    }

    async fn verify_erc20_transfer(
        &self,
        provider: &RootProvider<BoxTransport>,
        tx_hash: alloy::primitives::FixedBytes<32>,
        expected_to: alloy::primitives::Address,
        expected_amount: alloy::primitives::U256,
        token_address: alloy::primitives::Address,
        expected_symbol: Option<&str>,
    ) -> anyhow::Result<VerifyTransferResponse> {
        use alloy::primitives::{Address, FixedBytes, U256};
        use alloy::providers::Provider;

        let receipt = provider
            .get_transaction_receipt(tx_hash)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Transaction receipt not found"))?;

        let block_number = receipt.block_number;

        if !receipt.status() {
            return Ok(VerifyTransferResponse::Error {
                message: "Transaction failed (reverted)".to_string(),
                token_type: Some("erc20".to_string()),
                block_number,
            });
        }

        let actual_symbol = self.fetch_token_symbol(provider, token_address).await.ok();

        if let Some(expected) = expected_symbol {
            if let Some(ref actual) = actual_symbol {
                if !actual.eq_ignore_ascii_case(expected) {
                    return Ok(VerifyTransferResponse::Error {
                        message: format!(
                            "Token symbol mismatch: expected '{}', got '{}'",
                            expected, actual
                        ),
                        token_type: Some("erc20".to_string()),
                        block_number,
                    });
                }
            }
        }

        let transfer_signature: FixedBytes<32> =
            alloy::primitives::keccak256("Transfer(address,address,uint256)".as_bytes());

        for log in receipt.inner.logs() {
            if log.address() != token_address {
                continue;
            }
            if log.topics().len() < 3 || log.topics()[0] != transfer_signature {
                continue;
            }

            let to_address = Address::from_slice(&log.topics()[2].as_slice()[12..]);
            let amount = if !log.data().data.is_empty() {
                U256::from_be_slice(&log.data().data)
            } else {
                U256::ZERO
            };

            let to_matches = to_address
                .to_string()
                .eq_ignore_ascii_case(&expected_to.to_string());
            let amount_matches = amount >= expected_amount;

            if to_matches && amount_matches {
                return Ok(VerifyTransferResponse::Success {
                    actual_to: to_address.to_string(),
                    actual_amount: amount.to_string(),
                    token_type: "erc20".to_string(),
                    token_symbol: actual_symbol,
                    block_number,
                });
            }
        }

        Ok(VerifyTransferResponse::Error {
            message: format!(
                "No matching ERC20 Transfer event found to {} with amount >= {}",
                expected_to, expected_amount
            ),
            token_type: Some("erc20".to_string()),
            block_number,
        })
    }

    async fn fetch_token_symbol(
        &self,
        provider: &RootProvider<BoxTransport>,
        token_address: alloy::primitives::Address,
    ) -> anyhow::Result<String> {
        use alloy::sol;

        sol! {
            #[sol(rpc)]
            contract IERC20Symbol {
                function symbol() external view returns (string memory);
            }
        }

        let contract = IERC20Symbol::new(token_address, provider);
        let symbol = contract.symbol().call().await?._0;
        Ok(symbol)
    }

    /// Register a new account. Address derivation is chain-agnostic; no faucet funding at registration.
    ///
    /// The derivation index is allocated from a persisted sequential counter
    /// inside a single atomic writer command (P0 collision fix, replacing the
    /// old `DefaultHasher`-derived index that had birthday collisions at
    /// ~46k accounts and was unstable across Rust versions). The read-side
    /// existing-account check below is only a fast path; the authoritative
    /// check happens again inside the write transaction, so a re-register
    /// race can never allocate a second index for the same id.
    pub async fn register(&self, request: RegisterRequest) -> anyhow::Result<RegisterResponse> {
        use tracing::info;

        let existing = {
            let id = request.id.clone();
            self.db.blocking(move |db| db.get_account_by_id(&id)).await
        };
        if let Ok(Some((_index, existing_address, _webhook))) = existing {
            info!(
                "Account {} already exists with address {}",
                request.id, existing_address
            );
            return Ok(RegisterResponse {
                address: existing_address,
                funding_tx: None,
            });
        }

        let (index, address_str, created) = {
            let id = request.id.clone();
            let webhook_url = request.webhook_url.clone();
            let wallet = self.wallet.clone();
            self.db
                .blocking(move |db| {
                    db.register_account_auto(&id, &webhook_url, move |index| {
                        Ok(wallet.derive_address(index)?.to_string())
                    })
                })
                .await?
        };

        if created {
            info!(
                "Registered account {} with address {} (index: {})",
                request.id, address_str, index
            );
        } else {
            info!(
                "Account {} already exists with address {}",
                request.id, address_str
            );
        }

        Ok(RegisterResponse {
            address: address_str,
            funding_tx: None,
        })
    }
}
