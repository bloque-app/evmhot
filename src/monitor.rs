use crate::{
    config::ChainConfig,
    db::{Db, NewErc20Deposit, NewNativeDeposit, OutboxEntry},
    webhook::WebhookDeliverer,
};
use alloy::primitives::Address;
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::{Block, BlockNumberOrTag, Filter, Log};
use alloy::transports::{BoxTransport, TransportError};
use anyhow::Result;
use futures::future::BoxFuture;
use futures::StreamExt;
use std::str::FromStr;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

/// First wait of the rate-limit backoff, in ms; it doubles up to 16x this
/// (0.5 s -> 8 s). A static so tests can shrink it.
pub(crate) static RPC_BACKOFF_BASE_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(500);
/// Attempts per call on 429 / 403-archive / 5xx before the error is returned.
const RPC_BACKOFF_ATTEMPTS: u32 = 6;

fn backoff_delay(retry: u32) -> std::time::Duration {
    let base = RPC_BACKOFF_BASE_MS.load(std::sync::atomic::Ordering::Relaxed);
    std::time::Duration::from_millis(base.saturating_mul(1u64 << retry.min(4)))
}

/// Below this gap (in blocks) between last-processed and head, `catch_up` scans
/// block-by-block. Above it, it switches to the batched path (ranged `eth_getLogs`
/// plus concurrent block fetches) so a large backlog actually drains instead of
/// perpetually trailing a fast-moving chain.
const BATCH_CATCHUP_MIN_GAP: u64 = 10;

/// Information about a detected deposit for webhook notification
struct DepositInfo<'a> {
    id: &'a str,
    chain: &'a str,
    chain_id: u64,
    account_id: &'a str,
    registration_id: &'a str,
    tx_hash: &'a str,
    /// Sender of the inbound transfer (REQ-WH-9).
    from_address: &'a str,
    amount: &'a str,
    token_type: &'a str,
    token_symbol: Option<&'a str>,
    token_address: Option<&'a str>,
    token_decimals: Option<u8>,
}

pub struct Monitor {
    chain: ChainConfig,
    deliverer: Arc<WebhookDeliverer>,
    db: Db,
    provider: RootProvider<BoxTransport>,
    /// Allowlisted token contracts parsed as addresses, used to narrow
    /// eth_getLogs to the tokens we actually sweep. Empty (tests only) means
    /// no address filter is applied.
    allowed_token_filter: Vec<Address>,
}

impl Monitor {
    pub fn new(
        chain: ChainConfig,
        deliverer: Arc<WebhookDeliverer>,
        db: Db,
        provider: RootProvider<BoxTransport>,
    ) -> Self {
        let allowed_token_filter = chain
            .allowed_token_addresses
            .iter()
            .filter_map(|a| Address::from_str(a).ok())
            .collect();
        Self {
            chain,
            deliverer,
            db,
            provider,
            allowed_token_filter,
        }
    }

    #[cfg(test)]
    pub(crate) async fn catch_up_once(&self) -> Result<()> {
        self.catch_up().await
    }

    async fn catch_up(&self) -> Result<()> {
        let latest_block = self.provider.get_block_number().await?;
        let current_block = latest_block.saturating_sub(self.chain.block_offset_from_head);
        let chain_name = self.chain.name.clone();
        let last_processed = self
            .db
            .blocking(move |db| db.get_last_processed_block(&chain_name))
            .await?;

        let start_block = if last_processed == 0 {
            current_block
        } else {
            last_processed
        };

        info!("--------------------------------");
        info!(
            "[{}] Offset from head: {}",
            self.chain.name, self.chain.block_offset_from_head
        );
        info!("[{}] Start block: {}", self.chain.name, start_block);
        info!("[{}] Current block: {}", self.chain.name, current_block);
        info!(
            "[{}] Last processed block: {}",
            self.chain.name, last_processed
        );

        if start_block > current_block {
            return Ok(());
        }

        info!("--------------------------------");
        info!(
            "[{}] Processing blocks from {} to {}",
            self.chain.name, start_block, current_block
        );

        let gap = current_block - start_block;
        if gap > BATCH_CATCHUP_MIN_GAP && !self.allowed_token_filter.is_empty() {
            self.catch_up_batch(start_block, current_block).await
        } else {
            for block_num in start_block..=current_block {
                self.process_single_block(block_num).await?;
            }
            Ok(())
        }
    }

    /// Drains a large backlog in chunks of `catch_up_chunk_size` blocks: one
    /// address-filtered ranged `eth_getLogs` call per chunk for ERC20 transfers
    /// (bisecting on provider range/response-size errors), plus concurrent
    /// `eth_getBlockByNumber` fetches for native transfers. Checkpoints
    /// `last_processed_block` once per chunk, which is safe to replay because
    /// deposit recording (and the webhook it triggers) is idempotent.
    ///
    /// Requires a non-empty `allowed_token_filter`: an unfiltered ranged
    /// `eth_getLogs` across all Transfer events would be the same unbounded-response
    /// problem this path exists to avoid. Callers gate on this before invoking.
    async fn catch_up_batch(&self, start_block: u64, end_block: u64) -> Result<()> {
        let chunk_size = self.chain.catch_up_chunk_size.max(1);
        let mut chunk_start = start_block;

        while chunk_start <= end_block {
            let chunk_end = chunk_start.saturating_add(chunk_size - 1).min(end_block);
            info!(
                "[{}] Catch-up chunk {}..={} ({} blocks remaining after this chunk)",
                self.chain.name,
                chunk_start,
                chunk_end,
                end_block.saturating_sub(chunk_end)
            );

            self.process_erc20_transfers_ranged(chunk_start, chunk_end)
                .await?;
            self.process_native_range_concurrent(chunk_start, chunk_end)
                .await?;

            let chain_name = self.chain.name.clone();
            self.db
                .blocking(move |db| db.set_last_processed_block(&chain_name, chunk_end))
                .await?;
            chunk_start = chunk_end + 1;
        }

        Ok(())
    }

    /// Fetches and scans `[from_block, to_block]` for native deposits, up to
    /// `block_fetch_concurrency` blocks in flight at once. Uses `buffered` (not
    /// `buffer_unordered`) so results are collected in block order, keeping
    /// per-chunk checkpointing straightforward.
    async fn process_native_range_concurrent(&self, from_block: u64, to_block: u64) -> Result<()> {
        let concurrency = self.chain.block_fetch_concurrency.max(1) as usize;

        let results: Vec<Result<()>> = futures::stream::iter(from_block..=to_block)
            .map(|block_num| async move {
                let block = self.fetch_block_with_backoff(block_num).await?;
                self.handle_native_txs(&block).await?;
                // Deserializing a hydrated block is a synchronous, non-yielding
                // CPU burst once the HTTP response body lands; yielding here
                // gives the runtime a chance to schedule other tasks (other
                // chains' monitors, the webhook retry worker) between blocks
                // instead of one chunk's fetches monopolizing a worker thread.
                tokio::task::yield_now().await;
                Ok(())
            })
            .buffered(concurrency)
            .collect()
            .await;

        for result in results {
            result?;
        }
        Ok(())
    }

    /// One block with its transactions. On 429, 403, 5xx or a transport error it
    /// waits (0.5 s doubling to 8 s) and tries again, so a chunk keeps the blocks
    /// it already has instead of failing whole.
    ///
    /// Every block asked for here is at or below the head being processed, so a
    /// `null` answer means the endpoint that served this call lags the one that
    /// gave the head. It is retried (the pool rotates endpoints) and, if it
    /// stays null, an error: the cursor never moves past a block that was not
    /// read.
    async fn fetch_block_with_backoff(&self, block_num: u64) -> Result<Block> {
        let mut retry = 0;
        loop {
            let failure: anyhow::Error = match self
                .provider
                .get_block_by_number(BlockNumberOrTag::Number(block_num), true)
                .await
            {
                Ok(Some(b)) => return Ok(b),
                Ok(None) => anyhow::anyhow!(
                    "block {block_num} is not available from this endpoint yet (null answer for a block at or below the head)"
                ),
                Err(e) => e.into(),
            };
            retry += 1;
            let retryable = failure.downcast_ref::<TransportError>().is_none()
                || crate::rpc_pool::is_backoff_error(&failure);
            if !retryable || retry >= RPC_BACKOFF_ATTEMPTS {
                return Err(failure);
            }
            let wait = backoff_delay(retry - 1);
            warn!(
                "[{}] block {} fetch failed (attempt {}/{}), retrying in {:?}: {}",
                self.chain.name, block_num, retry, RPC_BACKOFF_ATTEMPTS, wait, failure
            );
            tokio::time::sleep(wait).await;
        }
    }

    async fn process_single_block(&self, block_num: u64) -> Result<()> {
        info!("[{}] Processing block {}", self.chain.name, block_num);

        let block = self.fetch_block_with_backoff(block_num).await?;
        self.handle_native_txs(&block).await?;
        self.process_erc20_transfers(block_num).await?;

        let chain_name = self.chain.name.clone();
        self.db
            .blocking(move |db| db.set_last_processed_block(&chain_name, block_num))
            .await?;
        Ok(())
    }

    /// Scans a hydrated block's transactions for native deposits to registered
    /// addresses. Shared by the per-block steady-state path and the batch
    /// catch-up path's concurrent block fetches.
    async fn handle_native_txs(&self, block: &Block) -> Result<()> {
        let Some(txs) = block.transactions.as_transactions() else {
            return Ok(());
        };

        for tx in txs {
            let Some(to) = tx.to else {
                continue;
            };
            let to_address_str = to.to_string();
            let from_address_str = tx.from.to_string();

            if from_address_str.eq_ignore_ascii_case(&self.chain.faucet_address) {
                info!(
                    "[{}] Skipping deposit from faucet: {:?}, Account: {}",
                    self.chain.name, tx.hash, to_address_str
                );
                continue;
            }

            let registration_id = {
                let addr = to_address_str.clone();
                self.db
                    .blocking(move |db| db.get_registration_id_by_address(&addr))
                    .await?
            };
            let Some(registration_id) = registration_id else {
                continue;
            };

            if tx.value < self.chain.min_deposits.native {
                info!(
                    "[{}] Skipping native deposit below minimum: tx={:?}, amount={}, min={}",
                    self.chain.name, tx.hash, tx.value, self.chain.min_deposits.native
                );
                continue;
            }

            info!(
                "[{}] Native deposit detected! Tx: {:?}, Address: {}, Registration ID: {}",
                self.chain.name, tx.hash, to_address_str, registration_id
            );

            let tx_hash_str = tx.hash.to_string();
            let amount_str = tx.value.to_string();
            let deposit_id = format!("{}:{}", self.chain.name, tx_hash_str);
            let deposit_info = DepositInfo {
                id: &deposit_id,
                chain: &self.chain.name,
                chain_id: self.chain.chain_id,
                account_id: &to_address_str,
                registration_id: &registration_id,
                tx_hash: &tx_hash_str,
                from_address: &from_address_str,
                amount: &amount_str,
                token_type: "native",
                token_symbol: None,
                token_address: None,
                token_decimals: None,
            };
            let outbox = self.build_deposit_detected_outbox(&deposit_info).await?;
            let deposit = NewNativeDeposit {
                chain: self.chain.name.clone(),
                tx_hash: tx_hash_str.clone(),
                account_id: registration_id.clone(),
                amount: amount_str.clone(),
                from_address: Some(from_address_str.clone()),
            };
            // REQ-WH-7: the deposit and its webhook are one transaction.
            let is_new_deposit = self
                .db
                .blocking(move |db| db.record_native_deposit_atomic(&deposit, outbox.as_ref()))
                .await?;
            if is_new_deposit {
                self.deliverer.notify_worker();
            }
        }

        Ok(())
    }

    /// Builds the ERC20 Transfer filter for `[from_block, to_block]`, narrowed to
    /// `allowed_token_filter` when non-empty (empty means no filter — tests only,
    /// see the field doc on `Monitor`).
    fn erc20_transfer_filter(&self, from_block: u64, to_block: u64) -> Filter {
        use alloy::primitives::FixedBytes;

        let transfer_signature: FixedBytes<32> =
            alloy::primitives::keccak256("Transfer(address,address,uint256)".as_bytes());

        let mut filter = Filter::new()
            .from_block(from_block)
            .to_block(to_block)
            .event_signature(transfer_signature);

        if !self.allowed_token_filter.is_empty() {
            filter = filter.address(self.allowed_token_filter.clone());
        }

        filter
    }

    async fn process_erc20_transfers(&self, block_num: u64) -> Result<()> {
        let filter = self.erc20_transfer_filter(block_num, block_num);

        let logs = self
            .get_logs_with_retry(
                &filter,
                self.chain.get_logs_max_retries,
                self.chain.get_logs_delay_ms,
            )
            .await?;

        for log in &logs {
            self.handle_erc20_log(log).await?;
        }

        Ok(())
    }

    /// Fetches ERC20 Transfer logs for `[from_block, to_block]` in one ranged
    /// `eth_getLogs` call. Used by the batch catch-up path.
    async fn process_erc20_transfers_ranged(&self, from_block: u64, to_block: u64) -> Result<()> {
        let logs = self.get_logs_ranged_bisect(from_block, to_block).await?;
        for log in &logs {
            self.handle_erc20_log(log).await?;
            // A busy chunk can carry many logs; yield between them so this
            // task doesn't hog a worker thread through the whole batch (see
            // the equivalent comment in `process_native_range_concurrent`).
            tokio::task::yield_now().await;
        }
        Ok(())
    }

    /// Ranged `eth_getLogs` that bisects on error instead of retrying the identical
    /// request. Providers cap `eth_getLogs` responses (e.g. Alchemy rejects a range
    /// with "Log response size exceeded" rather than returning a partial result), so
    /// a busy-token range that overflows the cap would otherwise fail the same way on
    /// every retry and wedge catch-up on that chunk forever. Splitting the range in
    /// half and recursing (down to a single block) makes `catch_up_chunk_size` a
    /// soft performance hint rather than a correctness requirement.
    fn get_logs_ranged_bisect(
        &self,
        from_block: u64,
        to_block: u64,
    ) -> BoxFuture<'_, Result<Vec<Log>>> {
        Box::pin(async move {
            let filter = self.erc20_transfer_filter(from_block, to_block);
            match self
                .get_logs_with_retry(
                    &filter,
                    self.chain.get_logs_max_retries,
                    self.chain.get_logs_delay_ms,
                )
                .await
            {
                Ok(logs) => Ok(logs),
                Err(e) => {
                    // A rate limit says nothing about the range: splitting it
                    // would only spend more requests. A 5xx, a timeout or an
                    // unreadable body after the whole backoff budget is how free
                    // nodes answer an oversized range, so that one is split.
                    if from_block >= to_block || crate::rpc_pool::is_rate_limited(&e) {
                        return Err(e);
                    }
                    warn!(
                        "[{}] get_logs failed for range {}..={} ({:?}), bisecting",
                        self.chain.name, from_block, to_block, e
                    );
                    let mid = from_block + (to_block - from_block) / 2;
                    let mut left = self.get_logs_ranged_bisect(from_block, mid).await?;
                    let right = self.get_logs_ranged_bisect(mid + 1, to_block).await?;
                    left.extend(right);
                    Ok(left)
                }
            }
        })
    }

    /// Handles a single ERC20 Transfer log: allowlist/faucet/min-deposit checks,
    /// idempotent recording, and webhook dispatch. Shared by the per-block
    /// steady-state path, the batch catch-up path's ranged log queries and the
    /// offline gap scan. Returns whether a new deposit was stored (`false` for a
    /// skip or an already-known identity).
    pub(crate) async fn handle_erc20_log(&self, log: &Log) -> Result<bool> {
        if log.topics().len() < 3 {
            return Ok(false);
        }

        let token_address = log.address();
        let from_address = Address::from_slice(&log.topics()[1].as_slice()[12..]);
        let to_address = Address::from_slice(&log.topics()[2].as_slice()[12..]);

        let from_address_str = from_address.to_string();
        let to_address_str = to_address.to_string();

        if from_address_str.eq_ignore_ascii_case(&self.chain.faucet_address) {
            info!(
                "[{}] Skipping ERC20 deposit from faucet: Token: {}, To: {}",
                self.chain.name, token_address, to_address_str
            );
            return Ok(false);
        }

        let registration_id = {
            let addr = to_address_str.clone();
            self.db
                .blocking(move |db| db.get_registration_id_by_address(&addr))
                .await?
        };
        let Some(registration_id) = registration_id else {
            return Ok(false);
        };

        if !self.chain.is_token_allowed(&token_address.to_string()) {
            debug!(
                "[{}] Skipping non-allowlisted ERC20 token: {}",
                self.chain.name, token_address
            );
            return Ok(false);
        }

        let amount = transfer_amount(log);

        let token_address_lc = token_address.to_string().to_lowercase();
        let min_deposit = self.chain.min_deposits.for_token(&token_address_lc);
        if amount < min_deposit {
            info!(
                "[{}] Skipping ERC20 deposit below minimum: token={}, amount={}, min={}",
                self.chain.name, token_address, amount, min_deposit
            );
            return Ok(false);
        }

        let token_info = self.get_or_fetch_token_metadata(token_address).await?;

        let Some(tx_hash) = log.transaction_hash else {
            return Ok(false);
        };
        let log_index = log.log_index.unwrap_or(0);
        let tx_hash_str = tx_hash.to_string();
        let deposit_id = format!("{}:{}:{}", self.chain.name, tx_hash_str, log_index);

        let token_addr_str = token_address.to_string();
        let amount_str = amount.to_string();
        let deposit_info = DepositInfo {
            id: &deposit_id,
            chain: &self.chain.name,
            chain_id: self.chain.chain_id,
            account_id: &to_address_str,
            registration_id: &registration_id,
            tx_hash: &tx_hash_str,
            from_address: &from_address_str,
            amount: &amount_str,
            token_type: "erc20",
            token_symbol: Some(&token_info.symbol),
            token_address: Some(&token_addr_str),
            token_decimals: Some(token_info.decimals),
        };
        let outbox = self.build_deposit_detected_outbox(&deposit_info).await?;
        // REQ-SW-19: detection logs the route of each deposit of a cctp_burn token.
        let route_line = outbox.as_ref().and_then(|o| {
            crate::cctp_routes::route_log_line(
                &self.chain.target_for_token(&token_addr_str),
                &o.webhook_url,
            )
        });
        let deposit = NewErc20Deposit {
            chain: self.chain.name.clone(),
            tx_hash: tx_hash_str.clone(),
            log_index,
            account_id: registration_id.clone(),
            amount: amount_str.clone(),
            token_address: token_addr_str.clone(),
            token_symbol: token_info.symbol.clone(),
            from_address: Some(from_address_str.clone()),
            block_number: log.block_number,
            block_hash: log.block_hash.map(|h| h.to_string()),
        };
        // REQ-WH-7: the deposit and its webhook are one transaction.
        let is_new_deposit = self
            .db
            .blocking(move |db| db.record_erc20_deposit_atomic(&deposit, outbox.as_ref()))
            .await?;
        if is_new_deposit {
            self.deliverer.notify_worker();
            if let Some(line) = route_line {
                info!(
                    "[{}] deposit {}:{} of {}: {line}",
                    self.chain.name, tx_hash_str, log_index, token_addr_str
                );
            }
        }

        Ok(is_new_deposit)
    }

    async fn get_logs_with_retry(
        &self,
        filter: &Filter,
        max_retries: u32,
        delay_ms: u64,
    ) -> Result<Vec<Log>> {
        use std::time::Duration;
        use tokio::time::sleep;

        let attempts = max_retries.max(1);
        let mut attempt = 0;
        let mut backoffs = 0;

        loop {
            attempt += 1;
            match self.provider.get_logs(filter).await {
                Ok(logs) => {
                    if attempt > 1 {
                        info!(
                            "[{}] get_logs succeeded with {} logs on attempt {}",
                            self.chain.name,
                            logs.len(),
                            attempt
                        );
                    }
                    return Ok(logs);
                }
                Err(e) => {
                    let e: anyhow::Error = e.into();
                    warn!(
                        "[{}] get_logs failed on attempt {}: {:?}",
                        self.chain.name, attempt, e
                    );
                    // Rate limited, 403-archive or 5xx: wait seconds, not 50 ms.
                    if crate::rpc_pool::is_backoff_error(&e) {
                        backoffs += 1;
                        if backoffs >= RPC_BACKOFF_ATTEMPTS {
                            return Err(e);
                        }
                        sleep(backoff_delay(backoffs - 1)).await;
                        continue;
                    }
                    if attempt >= attempts {
                        return Err(e);
                    }
                }
            }

            sleep(Duration::from_millis(delay_ms)).await;
        }
    }

    async fn get_or_fetch_token_metadata(&self, token_address: Address) -> Result<TokenInfo> {
        let token_address_str = token_address.to_string();

        let cached = {
            let chain_name = self.chain.name.clone();
            let addr = token_address_str.clone();
            self.db
                .blocking(move |db| db.get_token_metadata(&chain_name, &addr))
                .await?
        };
        if let Some((symbol, decimals, name)) = cached {
            return Ok(TokenInfo {
                address: token_address_str,
                symbol,
                decimals,
                name,
            });
        }

        match get_token_info(&self.provider, token_address).await {
            Ok(token_info) => {
                let chain_name = self.chain.name.clone();
                let addr = token_address_str.clone();
                let symbol = token_info.symbol.clone();
                let name = token_info.name.clone();
                let decimals = token_info.decimals;
                self.db
                    .blocking(move |db| {
                        db.store_token_metadata(&chain_name, &addr, &symbol, decimals, &name)
                    })
                    .await?;
                Ok(token_info)
            }
            Err(e) => {
                warn!(
                    "[{}] Failed to fetch token metadata for {}: {:?}",
                    self.chain.name, token_address, e
                );
                Ok(TokenInfo {
                    address: token_address_str.clone(),
                    symbol: "UNKNOWN".to_string(),
                    decimals: 18,
                    name: "Unknown Token".to_string(),
                })
            }
        }
    }

    /// Builds the `deposit_detected` outbox row. `None` when the registration
    /// has no webhook URL, in which case the deposit is stored without one.
    async fn build_deposit_detected_outbox(
        &self,
        info: &DepositInfo<'_>,
    ) -> Result<Option<OutboxEntry>> {
        let webhook_url = {
            let registration_id = info.registration_id.to_string();
            self.db
                .blocking(move |db| db.get_webhook_url(&registration_id))
                .await?
        };
        let Some(webhook_url) = webhook_url else {
            error!(
                "No webhook URL found for registration_id: {}",
                info.registration_id
            );
            return Ok(None);
        };

        let mut payload = serde_json::json!({
            "id": info.id,
            "chain": info.chain,
            "chain_id": info.chain_id,
            "event": "deposit_detected",
            "account_id": info.account_id,
            "registration_id": info.registration_id,
            "tx_hash": info.tx_hash,
            "from_address": info.from_address,
            "amount": info.amount,
            "token_type": info.token_type
        });

        if let Some(symbol) = info.token_symbol {
            payload["token_symbol"] = serde_json::json!(symbol);
        }
        if let Some(address) = info.token_address {
            payload["token_address"] = serde_json::json!(address);
        }
        if let Some(decimals) = info.token_decimals {
            payload["token_decimals"] = serde_json::json!(decimals);
        }

        Ok(Some(OutboxEntry {
            id: info.id.to_string(),
            event: "deposit_detected".to_string(),
            registration_id: info.registration_id.to_string(),
            webhook_url,
            payload: payload.to_string(),
        }))
    }
}

use alloy::sol;

sol! {
    #[allow(missing_docs)]
    #[sol(rpc)]
    contract IERC20 {
        event Transfer(address indexed from, address indexed to, uint256 value);

        function balanceOf(address account) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function symbol() external view returns (string memory);
        function decimals() external view returns (uint8);
        function name() external view returns (string memory);
    }
}

#[derive(Debug, Clone)]
struct TokenInfo {
    #[allow(dead_code)]
    address: String,
    symbol: String,
    decimals: u8,
    name: String,
}

/// The `value` of a `Transfer` log (zero when the data is empty).
pub(crate) fn transfer_amount(log: &Log) -> alloy::primitives::U256 {
    use alloy::primitives::U256;
    if log.data().data.len() >= 32 {
        let amount_bytes: [u8; 32] = log.data().data[..32]
            .try_into()
            .expect("slice length is 32");
        U256::from_be_bytes(amount_bytes)
    } else if !log.data().data.is_empty() {
        U256::from_be_slice(&log.data().data)
    } else {
        U256::ZERO
    }
}

async fn get_token_info(
    provider: &RootProvider<BoxTransport>,
    token_address: Address,
) -> Result<TokenInfo> {
    let contract = IERC20::new(token_address, provider);

    let symbol = contract.symbol().call().await?._0;
    let decimals = contract.decimals().call().await?._0;
    let name = contract.name().call().await?._0;

    Ok(TokenInfo {
        address: token_address.to_string(),
        symbol,
        decimals,
        name,
    })
}

use crate::traits::Service;
use async_trait::async_trait;

#[async_trait]
impl Service for Monitor {
    async fn run(&self) {
        use std::time::Duration;
        use tokio::time::sleep;

        info!("[{}] Starting Monitor in Polling mode", self.chain.name);
        loop {
            if let Err(e) = self.catch_up().await {
                error!("[{}] Error in monitor loop: {:?}", self.chain.name, e);
            }
            sleep(Duration::from_secs(self.chain.poll_interval)).await;
        }
    }
}
