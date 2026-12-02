<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/lockup-dark.svg">
    <img src="docs/brand/lockup.svg" alt="evmhot by bloque" height="64">
  </picture>
</p>

# evmhot

evmhot administers EVM hot wallets for deposits: a deposit address per registered party, monitoring of
every arrival, gas from a faucet, and sweeps to a configured target. It is part of Bloque's open-source tech
family.

It runs as one self-contained service for **several networks at once** (for example Polygon and Base): one
process, one store, one HTTP API. The same deposit address works on every configured network. The crate is also a
library (`evmhot`) that another program can embed; the HTTP surface lives in the binary only.

[`WEBHOOK_SPEC.md`](WEBHOOK_SPEC.md) describes the webhook payloads.

## How it works

Per network, a **monitor** reads blocks and logs, stores deposits of admitted tokens (and native coin) to
registered addresses and enqueues a `deposit_detected` webhook. A **sweeper** funds gas from the **faucet** just in
time, moves the address's balance to the network's sweep target and enqueues `deposit_swept`. A shared **webhook
worker** delivers the outbox at least once. Keys come from two mnemonics held only in memory.

## Configuration

Secrets and process settings come from the environment; per-network settings come from `chains.toml`.

| Variable | Required | Meaning | Default |
|---|---|---|---|
| `MNEMONIC` | yes | Deposit mnemonic; derives every deposit address | |
| `FAUCET_MNEMONIC` | yes | Faucet mnemonic; pays sweep gas | |
| `CHAINS_CONFIG` | no | Path to `chains.toml` | `chains.toml` |
| `DATABASE_URL` | no | `postgres://...` URL, or a SQLite file (`sqlite:wallet.db`) for a quick local run | `sqlite:wallet.db` |
| `DB_TLS_MODE` | no | Postgres TLS: `verify-ca` (default) or `disable` for a local server | `verify-ca` |
| `DB_POOL_SIZE` / `DB_READ_POOL_SIZE` | no | Postgres pool size / SQLite read-pool size | |
| `PORT` | no | HTTP port | `3000` |
| `DEFAULT_CHAIN` | no | Network the default `/evm/block_number` routes act on; unset or unknown falls back to the first `[[chains]]` entry | first chain |
| `WEBHOOK_JWT_TOKEN` | no | Bearer token sent to webhook URLs and required by `/admin/*` | |
| `WEBHOOK_MAX_RETRIES`, `WEBHOOK_RETRY_DELAY_MS`, `WEBHOOK_RETRY_POLL_INTERVAL`, `WEBHOOK_RETRY_BATCH_SIZE`, `WEBHOOK_LEASE_SECONDS` | no | Webhook delivery tuning | `5`, `1000`, `30`, `50`, `60` |
| `RUST_LOG` | no | Log filter | `evmhot=info` |

`LEGACY_CHAIN` and the `migrate_*` binaries only serve the one-off redb/SQLite to Postgres imports.

### `chains.toml`

Copy [`chains.toml.example`](chains.toml.example). Each `[[chains]]` block configures one network: `name`,
`chain_id`, `rpc_url` (HTTP polling only) and optionally `rpc_urls` (more endpoints to fail over to; with more than one, `block_offset_from_head` must be at least 10), `treasury_address` (the default sweep target), `faucet_address`,
`existential_deposit`, a non-empty `allowed_token_addresses`, and optionally `token_treasuries` (a per-token sweep
target), `token_targets` (see below), `min_deposits`, `min_deposit_default`, `min_deposit_native`, `poll_interval` and
`block_offset_from_head`, and `faucet_low_balance` (amendment 0007: below this faucet balance, in wei, evmhot raises
`EVMHOT_ALERT kind=faucet_low`, checked every 5 minutes and repeated hourly; default 20 × `existential_deposit`). Use a separate RPC key per network in production so one busy network cannot exhaust
another's quota.

RPC behaviour (amendment 0006). With several endpoints, a call fails over to the next one on a 429, 401-404, 413, a 5xx,
a timeout, or a refusal of the method or range, and a 429 cools the endpoint down for 10 s. These rules apply to a
chain with a single `rpc_url` too, minus the failover: block fetches and `eth_getLogs` wait and retry on a 429 or
5xx (0.5 s doubling to 8 s, 6 attempts) instead of failing the chunk at once; a 429 never splits a log range, a 5xx
splits it only after the retries; a `null` block at or below the head is an error, never skipped; and a faucet top-up
that was sent counts as sent, with no second top-up to that address for 2 minutes.

A token's sweep target is, in order: its `[chains.token_targets."0x..."]` table, its `token_treasuries` address, or the
network's `treasury_address`. The native coin always uses `treasury_address`. A token is listed in `token_treasuries`
or in `token_targets`, not both.

| `token_targets` key | Meaning |
|---|---|
| `kind` | `"transfer"` (sweep to `address`) or `"hold"` (detect and notify, never sweep). Changing a held token to `"transfer"` and restarting releases its held deposits on the first pass. |
| `address` | Required for `transfer`; not allowed for `hold`. |
| `min` | Smallest sweep, in the token's minor units. A balance below it (or, with `per_sender`, one sender's unswept total) waits for later deposits. |
| `max` | Largest sweep. A larger amount is swept in several sweeps, each at most `max`; `deposit_swept` lists them all in `sweeps` and is sent once, after the last. A remainder below `min` is topped up from the previous part when both can stay in bounds, otherwise it stays in the deposit address. |
| `admits_only` | `true` when the address admits only this token. The process refuses to start if another token, the native coin or the network default target routes to that address; the error names the conflict. |
| `per_transfer` | `true` to sweep each inbound deposit on its own (one sweep per transfer, never combined with another, even from the same sender): the amount is that deposit's amount minus what was already swept for it (never capped to the balance: a shortfall goes to review), and a deposit above `max` is split into parts that all belong to it. This is the setting for a Safe-style target that routes one hot wallet to one user. A deposit with no recorded sender goes to review (`no_sender`); a balance below what the deposits are owed goes to review (`balance_shortfall`). Refused at load if `min` is above the token's detection minimum (`min_deposits` or `min_deposit_default`), since a stored deposit below `min` could never be swept alone. Not combinable with `per_sender`. |
| `notify_url`, `notify_token_env` | Optional second destination. Every token `deposit_swept` for a deposit settled into this target is also delivered to `notify_url` (same payload, same atomic outbox write as the registration webhook, same retries and leases) with `Authorization: Bearer <token>`, the token read from the environment variable `notify_token_env` names (production: `EVMHOT_SWAP_NOTIFY_TOKEN`). Startup fails if `notify_url` is set and that variable is empty or unset. The token is never written to the config, the store or the logs, and the registration webhook's token is never sent to this URL. Its outbox row is keyed `(id, "deposit_swept:notify")`. A notify delivery is retried for at least two hours (one attempt a minute, or per the worker's poll interval if longer), not on the registration webhooks' short schedule; when it finally fails, `EVMHOT_ALERT kind=notify_failed network=… deposit=…` is logged at ERROR, because that sweep is otherwise never registered at the swap service, and `POST /admin/retry_webhooks` with event `deposit_swept:notify` brings it back. Its outbox row is keyed `(id, "deposit_swept:notify")`, so it never collides with the registration webhook's `(id, "deposit_swept")`; the payload's `event` is still `deposit_swept`. Not for `hold` targets. |
| `per_sender` | `true` when each sweep needs one refund address. A sweep moves one sender's unswept deposits (not the whole balance) and never mixes senders; deposits with no recorded sender (stored before senders were) are swept one at a time. |

Each sweep is one `transfer` call into the target. evmhot reads the sweep's coordinate (transaction hash, block number,
block hash, block-level log index of the `Transfer` into the target, amount) from the receipt and reports it in
`deposit_swept` ([`WEBHOOK_SPEC.md`](WEBHOOK_SPEC.md)). A sweep whose receipt shows a revert is a failure and is never
reported.

**Sweep sending: one signed transaction per deposit address.** Nonces belong to an address, so evmhot keeps at most one
signed, unresolved transaction per deposit address, across every token and the native coin. Every sweep, native
included, goes through a sweep intent:

1. The intent is stored first (deposits, part, amount, target). The transaction is then signed locally with an explicit
   nonce, its nonce, hash and signed bytes are stored on the intent, and it is broadcast. A broadcast error (a
   rate-limited public RPC, a lost answer) is not an error: the intent is open with its bytes, and no receipt is ever
   waited for inside a pass. The pass for that address ends at its first send.
2. At the start of each pass the address's open intent is resolved before anything else is planned. A receipt settles
   it (a revert fails it; the failure is counted, REQ-SW-4). With no receipt and the nonce still free, the same bytes
   are broadcast again (an evicted transaction comes back; a known one is a no-op). An intent keeps its nonce for
   good: it is **never dropped** once signed. If it is underpriced (its max fee is below the current estimate) after 10
   waiting passes, it is re-signed **at the same nonce** with both fee fields raised by at least 10% (or to the
   current estimate), the new hash is stored next to the old, and it is broadcast; at most one of them can land. If
   the nonce is used and none of our hashes has a receipt, it waits: receipt indexing on a public or load-balanced RPC
   can lag the nonce. Only after 64 blocks and 128 seconds (by block timestamps; about 640 blocks on Base, about 85 on Polygon) past the nonce first being seen used does it conclude that something outside
   evmhot used the key, and send the deposits to review (`review_gone`). That verdict is still **watched**: every pass
   reads the receipts of such intents, and if one of our hashes shows up the sweep is recorded through the normal path,
   the deposits go back to `detected` in the same transaction (as do the address's deposits of that token that went to
   `balance_shortfall` while the sweep's amount was reserved), and `EVMHOT_ALERT kind=review_self_resolved` is raised
   once, only when the receipt really matches the plan. The deposits of a watched intent are never planned, whatever
   their status. A watched intent that cannot be read this pass (an RPC error, a damaged stored hash) is logged and
   skipped; it does not stop the rest. The operator's retry is refused until the watch ends: 5,000 blocks and 10,000 seconds (about 50,000 blocks on Base, about 6,667 on Polygon; if the timestamps cannot be read, `sweep_stuck` at twice the blocks and an end on blocks alone at ten times) counted from
   when the review began (the "nonce used" verdict), not from the nonce first being seen used. Only an intent that was never signed (a crash before signing) is
   dropped. A sweep that sits unmined with its nonce free raises `EVMHOT_ALERT kind=sweep_stuck` once after 30 minutes
   (it is still rebroadcast and, if underpriced, repriced).
3. A split sends one part per pass and re-reads the balance for the next; a long split on one token therefore holds
   back the address's other tokens and its native sweep until it ends. With `per_transfer` the parts are
   `ceil(remaining / ceil(remaining / max))`, near equal.

A deposit is moved to `needs_review` (never auto-settled or auto-retried, no `deposit_swept`,
`EVMHOT_ALERT kind=... network=... deposit=... tx=...` logged at ERROR, counted in the sweeper's queue log; native
deposits too) when:
`sweep_review` the receipt succeeded but has no matching `Transfer` or its value differs from the planned amount, or
the nonce was used by another transaction; `balance_shortfall` a `per_sender` or `per_transfer` pair holds less than is
owed on it (the live deposits plus those waiting for a person, whose amounts are **reserved**; nothing is ever swept
with a capped amount); `no_sender` a deposit with no recorded sender sits on a `per_sender`/`per_transfer` target.
Whole-balance targets cannot reserve, so on them any `needs_review` or `failed` deposit blocks the pair
(`EVMHOT_ALERT kind=pair_blocked`, once, naming it); `per_sender` and `per_transfer` pairs keep sweeping what they can
account for. `POST /admin/retry_sweeps` (with the operator token) is the only route that moves a `needs_review` or
`failed` deposit back to `detected`. It refuses, naming the transaction, while an intent of that deposit is unresolved,
and it **closes** that deposit's review intents (`closed_by_operator`); it never re-opens them. What is owed is then
computed from recorded sweeps alone. If the transfer that was reviewed had really moved the funds and no sweep is
recorded, the address is empty and the zero-balance rule (REQ-SW-3) settles the retried deposit after 10 passes with no
`deposit_swept`: retrying such a review is the operator's word that the deposit needs nothing more.

**Native sweeps.** The gas for the native sweep is estimated by the node (a contract treasury's receive function can
cost more than 21,000 gas, or revert). A native sweep that fails to estimate or reverts on chain counts toward
REQ-SW-4; the fifth sends the native deposits to `needs_review` (`kind=native_sweep_failed`, `EVMHOT_ALERT`) instead of
retrying forever. A faucet top-up whose receipt times out is a transient funding error, not a sweep failure.

**Limits.** A dust remainder below `min` stays owed (`EVMHOT_ALERT kind=dust`, once): the deposits are not settled and a
later deposit lifts it. At load, `max = 0` and `min > max` are refused, and for `per_transfer` so is any `max` with
`2 * min > max + 1` (the even split of a deposit above `max` has parts of at least `(max + 1) / 2`).

## HTTP API

Bodies are JSON; errors are a status code with a plain-text body. The surface is meant for an internal network:
`/evm/register` and `/evm/verify_transfer` are unauthenticated.

| Route | Request | Response |
|---|---|---|
| `GET /evm/health` | | `200 {"status": "OK (chains: ...)", "enabled": true}`; `status` is `"error"` when the store's writer is down |
| `POST /evm/register` | `{"id", "webhook_url"}` | `{"address"}` (same address for the same `id`); `503` while the store's write queue is full |
| `POST /evm/verify_transfer` | `{"chain", "tx_hash", "to_address", "amount", "token_type", "token_address"?, "token_symbol"?}` | `{"status": "success", "actual_to", "actual_amount", "token_type", ...}` or `{"status": "error", "message", ...}`; reads the chain, writes nothing |
| `GET /evm/block_number` | | `{"block_number"}`: the default network's cursor |
| `POST /evm/block_number` | `{"block_number"}` | `{"block_number"}`: moves the default network's cursor |
| `GET /evm/chains/{chain}/block_number` | | `{"chain", "block_number"}` |
| `POST /evm/chains/{chain}/block_number` | `{"block_number"}` | `{"chain", "block_number"}` |
| `POST /admin/retry_sweeps` | `{"chain", "tx_hash", "log_index"?}` | `{"retried", "token_type", "settled"}`; reads the receipts of the deposit's earlier sweeps first. If one had landed, the sweep is recorded instead (`settled: true`, `retried: false`, `deposit_swept` follows); if one succeeded without the planned `Transfer`, the retry is refused |
| `POST /admin/retry_webhooks` | `{"id", "event"}` | `{"retried", "status"}`; `event` is `deposit_detected`, `deposit_swept`, or `deposit_swept:notify` for the copy sent to a target's `notify_url` |

`/admin/*` needs `Authorization: Bearer <WEBHOOK_JWT_TOKEN>`. Moving a cursor backwards replays detection; deposits
are recorded at most once, and webhooks already delivered are not sent again.

## Run it locally with public RPCs

The development mnemonics in `env.docker.example` are the well-known anvil/hardhat ones. They are public; never
send real funds to their addresses.

```sh
cp env.docker.example .env
cat > chains.toml <<'TOML'
[[chains]]
name = "polygon"
chain_id = 137
rpc_url = "https://polygon-bor-rpc.publicnode.com"
treasury_address = "0x2222222222222222222222222222222222222222"   # placeholder
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"      # address of the dev faucet mnemonic
existential_deposit = "10000000000000000"
allowed_token_addresses = ["0xc2132D05D31c914a87C6611C10748AEb04B58e8f"]   # USDT on Polygon

[[chains]]
name = "base"
chain_id = 8453
rpc_url = "https://mainnet.base.org"
treasury_address = "0x1111111111111111111111111111111111111111"   # placeholder
faucet_address = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
existential_deposit = "10000000000000000"
allowed_token_addresses = ["0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913"]   # USDC on Base
TOML
docker compose up --build        # evmhot + Postgres on http://localhost:3000
curl -s localhost:3000/evm/health
curl -s -X POST localhost:3000/evm/register -H 'content-type: application/json' \
  -d '{"id":"party-1","webhook_url":"https://example.com/hook"}'
```

Or without Docker: `cp .env.example .env`, put the same `chains.toml` in place, and `cargo run --bin evmhot` (SQLite
file by default).

Public RPC endpoints are rate limited; they are for trying the service out, not for production.

## Gap scan

`evmhot-gapscan` finds token deposits evmhot missed while it was down, so they can be stored before the cursor jumps
to the present. It is cheap in RPC calls: it reads `balanceOf` for every registered address and admitted token at one
block `B` through Multicall3, then fetches inbound `Transfer` logs only for addresses with a non-zero balance. It
reads the same `chains.toml` and `DATABASE_URL` as evmhot (no mnemonics needed) and judges logs by the monitor's own
rules; with `--apply` it stores them through the monitor's code path, so identity, once-only storage and the
`deposit_detected` outbox row are the same as live detection.

```sh
# 1. Dry run (the default): writes nothing to the store, prints a report, writes gapscan-report.csv.
evmhot-gapscan --chain polygon

# 2. Review the report. Anything under "UNEXPLAINED BALANCE" is balance the transfers found do not explain
#    (transfers before --from, or a leftover). Understand it before going on.

# 3. Store the deposits, at the same block as the dry run. Safe to repeat: known deposits are not written twice.
evmhot-gapscan --chain polygon --block <B> --apply

# 4. Separate step: move the cursor to B once the deposits are stored.
evmhot-gapscan --chain polygon --block <B> --apply --set-cursor
```

Flags: `--from` (first block of the gap; default the network's stored cursor), `--block` (block `B`; default the head
minus `block_offset_from_head`), `--batch-size` (addresses per Multicall3 call, default 500), `--log-range` and
`--log-addresses` (blocks and recipients per `eth_getLogs`, defaults 50000 and 20; a refused range is split),
`--csv` (report path), `--multicall`. `--set-cursor` needs `--apply`, `--block` and one `--chain`, so the cursor
cannot skip a part of the chain. After step 3 or 4 the cursor may already be at `B`, so a re-run needs `--from`.
Stop the service while applying, so it does not move the cursor underneath the scan. `--include-native` is reserved
and refused: the native coin is not scanned.

## Container image

CI publishes `ghcr.io/bloque-app/evmhot` on every push to `main` (tags `main` and `sha-<commit>`) and on `v*` tags.
The image runs as a non-root user and holds only the `evmhot` binary; migrations and the CA bundle are compiled in.
Mount your `chains.toml` at `/etc/evmhot/chains.toml` (or set `CHAINS_CONFIG`) and pass the secrets as environment.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test        # the Postgres backend tests need Docker; they skip when it is not available
```

As a library: `HotWalletService::new(config)`, `start_background_services()`, `register`, `verify_transfer`,
`get_block_number_async`, `set_block_number`, `retry_sweep`, `retry_webhook`.

## Holding deliveries

`WEBHOOK_DELIVERY_PAUSED=1` keeps every webhook and notify delivery `pending` in the outbox: no HTTP request is made
and no attempt is counted, while detection and sweeps run as usual. evmhot logs
`EVMHOT_ALERT kind=deliveries_paused` at start. Unset it and restart to send everything held, in order. The cutover
uses it so the first sweeps reach the Safe before the services that consume `deposit_swept` are ready.
