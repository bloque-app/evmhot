# Amendment 0011: two independent operators agree before evmhot records money

**Status:** proposal, not ruled, not built. `SPEC.md` is unchanged until it is ruled.
**Target:** `SPEC.md` 0.2.15
**Date:** 2026-12-16 (revised eleven times the same day after review)
**Rulings applied:** R16 (`notes/RULINGS.md`): production runs on public RPC endpoints, and its safety comes from two
independent nodes agreeing on one outcome. R16 has been the rule since 9 Nov. Only the sender check before a burn
(`REQ-SW-17`) follows it today. This amendment says how the rest does (the queue's F-002b).
**Rationale in one line:** one endpoint that lags, sits on another fork or answers wrongly can make evmhot record a
deposit that never happened, miss one that did, or settle a sweep that didn't mine. A second operator makes each of
those need two failures at once.

## Threat model

The faults in scope are, for one operator at a time:

- **lag:** blocks not yet indexed, answered as empty logs or `null`;
- **another fork**;
- **a wrong answer**, by bug or on purpose, including invented or withheld logs, receipts, balances and headers.

Two operators that fail the same way at the same time are out of scope. So is an operator that proxies another
configured operator's nodes; A1 is how the configuration avoids that.

Under this amendment, no money is recorded on one operator's word. Each of these needs two operators to agree:

- a deposit stored;
- a deposit settled;
- a cursor moved;
- a webhook sent;
- a `verify_transfer` success.

One operator can still slow evmhot down: it can stop detection on a network or send deposits to review. Each of those
raises an alert (A7).

## A1: operators (`REQ-AG-1`)

A `[[chains]]` table MAY set `agreement = true`. Its default is `false`, so a development setup with one local node keeps
working. `agreement` is a known key (`REQ-CF-1`).

With `agreement = true`, each endpoint of the pool has an operator:

- Any endpoint MAY carry an explicit operator: `rpc_operators = { "<host:port>" = "<name>" }`. The key is the host and
  port, without the userinfo part. A URL with no explicit port uses its scheme's default (`https` 443, `http` 80). The
  key is never the full URL, which can carry an API key. With the port in the key, two nodes on one IP or on
  `localhost` can be two operators, as in tests.
- An endpoint with no explicit operator takes its host's registrable domain: the public suffix plus one label, so
  `polygon-bor-rpc.publicnode.com` and `base-rpc.publicnode.com` are both `publicnode.com`.
- An IP address or `localhost` has no registrable domain. It MUST carry an explicit operator, or the configuration is
  refused at load.
- A network with fewer than **two** operators is refused at load.
- The test and production templates MUST name every operator explicitly, and MUST list at least **three** per
  network. Two different domains can sit on one backend, because aggregators proxy other providers' nodes. That is
  why the templates name operators rather than trust the domain rule. Two is the least for correctness. With exactly
  two operators, one bad operator stops detection on that network (A2), which is worse liveness than today. A third
  operator keeps detection going.

## A2: readers (`REQ-AG-2`)

A **reader** is one operator, pinned for a whole unit of work: a range, a receipt check or a balance check.

- A reader's calls go only to that operator's endpoints. It fails over among them by amendment 0006's rules, and
  never to another operator. This needs a per-operator call path in the pool. Today's pool (`src/rpc_pool.rs`) gives
  each call to the next endpoint in turn and fails it over to any endpoint.
- Every check below uses two readers with different operators.
- **Which pairs.** Each network has a **pass pair**, which the monitor uses for ranges, the sweeper uses for its
  pass (the pass height, A5's balances and the shortfall checks of A6), and `verify_transfer` uses for its answers
  (A6). A disagreement in any of them moves the pass pair. Each open intent has its own **intent pair** for
  its receipts (A4). A pair is kept for as long as it agrees.
- **Rotation.** The pairs of a network's operators are taken in one fixed order (for operators A, B, C: AB, BC, CA).
  After a disagreement the next attempt moves to the next pair at once. After 10 minutes of *not yet* it moves too,
  but only for a *not yet* on a reader's side. The test: one reader **alone** causes it.
  - **Heads.** Each reader's own head minus the offset is compared with what the check needs (the next range's end,
    a receipt's block, a floor). The *not yet* is that reader's when its value is short and the other's isn't. This is
    how the monitor leaves a pair whose one head is stuck low: the detection height (the minimum) holds the cursor
    back, while the other reader's head alone would let it move.
  - **A head that trails.** A reader can trail the tip and keep moving, so it is never short of the next range for
    long, and the cursor keeps moving behind it. So heads are also compared with each other. When one reader's head
    holds the detection height, note `T`, the other reader's head minus the offset. If 10 minutes later the low
    reader's head minus the offset is still below `T`, it trails by more than 10 minutes: that is its *not yet*. The
    pair moves, and `rpc_disagreement` is raised (A7). An honest pair's heads differ by a block or two and catch up
    within seconds, so this never fires on them.
  - **Whose heads.** Every head test is on the **pass pair**, since the detection height comes from it (A3). That
    includes a receipt waiting on the detection height: a short head there moves the pass pair, not the intent
    pair. An intent pair moves on its own readers' answers only (a `null`, failed calls, a disagreement).
  - **Answers.** It alone answers `null`, or its calls alone fail.

  A *not yet* that both readers give alike, or that a rule gives, never moves a pair: both heads short of what the
  check needs, a transaction both agree they haven't seen, a hold on a deposit with no block. So no caller of
  `verify_transfer`, which is unauthenticated, can churn the pass pair by asking about a made-up hash.
- **Bound.** One bad operator sits in `n − 1` of the pairs, for `n` operators. So on *not yet* it can hold a check for
  up to `n − 1` rotation steps, 10 minutes each: up to 20 minutes with three operators. On disagreement the steps are
  immediate.
- **Height after a change.** A new pair's detection height (A3) can be lower than the last pair's. Nothing that has
  happened is undone by that. The monitor never moves the cursor past the detection height, so a lower height just
  waits. The floor of A5 refuses a balance read below what is already recorded. A window's block count (A4) keeps the
  highest agreed height it has seen.

## A3: detection agrees on each range (`REQ-AG-3`)

The **detection height** of a network becomes `min(head₁, head₂) − offset`. Each head is read by its own reader in
the same attempt. Once `REQ-DT-8` (finalized or safe) is built, it becomes the minimum of both readers' finalized or
safe block instead. It is computed from the network's pass pair (A2), in the monitor and in the sweeper alike. The
sweeper's `detection_height()` reads one head today (`src/sweeper.rs`). Every rule that compares against a head or the
detection height uses this one:

- the cursor (`REQ-DT-1`);
- the offset (`REQ-DT-7`);
- the receipt and finality checks of `REQ-SW-5`, `REQ-SW-16` and `REQ-SW-18`;
- the **block counts** of the `REQ-SW-13` windows and the watch after review (amendment 0009). The block at which a
  nonce was first seen used is noted only once both readers agree that it is used, at the agreed height. The current
  block is the agreed height too, never one reader's head. Otherwise one reader could start a window early, or one
  high head could end it on blocks alone, once ten times its blocks have passed;
- the **destination head** that a burn records before signing (`REQ-SW-16`, `src/sweeper_cctp.rs`). It is where the
  `MessageReceived` search starts (`src/sweeper_mint.rs`), and it is stored on the part. It is the minimum of both
  readers' heads on the destination network. One too-high head would start the search above the real mint, and the
  mint would never be found, whatever the rotation does after.

A reader that reports a head too high can't push a range toward the tip, or end a window early.

For each range `[a, b]` the monitor processes (`REQ-DT-5`; a single block is `[a, a]`), both readers read the range
in full, each on its own:

- **Token logs.** Each reader asks for the `Transfer` filter of `REQ-DT-2` over `[a, b]`. Each splits the range by its
  own operator's limits (`REQ-DT-11`'s bisection, per reader: "once every endpoint *of that reader* has refused it").
  Each reader's logs are its union over its splits.
- **Comparison.** The two sets are compared log by log: `address`, `topics`, `data`, `blockHash`, `blockNumber`,
  `transactionHash` and `logIndex` must all match. A log with `removed = true`, or missing any of those fields, makes
  the range disagree. A missing `logIndex` is never read as 0, as `src/monitor.rs` does today. Each log's `blockHash`
  MUST equal the agreed hash at its height (see below). Both sets are filtered against **one** snapshot of the
  registrations, taken before either read.
- **Native deposits.** Each reader fetches every block of `[a, b]` in full. The two readers MUST return:
  - the same hash for every block;
  - the same `parentHash` links;
  - the same list of transaction hashes per block, with the same `from`, `to` and `value` for every transaction to a
    deposit address.

  Fetching both in full doubles the native cost, but it is the only way that holds against a reader that answers
  wrongly. The hash fields are what the endpoint says. evmhot doesn't recompute them, so a reader could send true
  hashes with false transactions. Recomputing headers and `transactionsRoot` locally would end the second fetch. That
  needs the Bor and OP-stack transaction types, including `0x7e`, so it's deferred (open question 4).
- **Agreement.** A range agrees only when all of the above match. Only then are its deposits stored, its webhooks
  queued and the cursor moved (`REQ-DT-1`).

When the range doesn't agree:

- **Not yet:** the detection height is below the next range's end, so no range is read; or a reader answers `null`
  for a block in the range; or its calls fail (429s, timeouts, every endpoint of that operator cooled). A2's test says
  which of these move the pair. Nothing is stored. The pass ends, and the range is read
  again next pass.
- **Disagreement:** any field above differs. Nothing is stored, and the pair is replaced (A2).

## A4: settlement agrees on each receipt (`REQ-AG-4`)

Before evmhot acts on a receipt (a sweep, an approval, a burn, a relay or a mint lookup), two readers MUST return it
with the same block hash, status and logs (the whole log, as in A3). This covers `REQ-SW-5`, `REQ-SW-13`,
`REQ-SW-16` and `REQ-SW-18`. The receipt's block MUST be at or below the detection height.

The windows of `REQ-SW-13` and amendment 0009 keep counting chain blocks and chain seconds whatever the endpoints say.
What changes is what may close or open them:

- A receipt that only one reader of the current pair returns is **not yet**, not a disagreement. It is not acted on,
  and the check stays with that pair for up to 10 minutes. Then the pair moves on by A2's rotation, and `rpc_disagreement`
  is raised (A7). Two readers returning different receipts for one hash is a disagreement, and the pair moves at once.
- While a reader of the current pair returns a receipt for one of the intent's hashes, the intent can't get the "no
  receipt of ours" verdict, and a watch after review can't close. Only the current pair counts. A receipt that one
  operator claims, and that a later pair of two other operators both answer `null` for, no longer blocks it. So one
  bad operator can delay the verdict by up to `n − 1` rotation steps (A2), 20 minutes with three operators, not for
  ever.
- The "no receipt of ours" verdict, which sends deposits to review and, for a relay intent, pauses the relayer, MUST
  have both readers of one pair answer `null` for **every** hash of the intent, and both agree that the nonce is used.
  Today `src/sweeper.rs` can reach it on one endpoint's `null` and another endpoint's nonce.
- **The retry gate.** An operator's retry (`settle_landed_before_retry`, `src/sweeper.rs`) goes ahead only when nothing
  landed. "Nothing landed" MUST likewise be both readers of one pair answering `null` for every hash. Otherwise one
  reader withholding a landed receipt would let the retry sweep again, and on an owed-mode target it would pay from
  other deposits' funds.
- The block timestamps that measure a window's seconds come from the agreed headers.

## A5: balances that settle agree (`REQ-AG-5`)

Every balance read that **settles** a deposit needs two readers that read the same value at the same block. Two paths
settle on a balance today:

- `REQ-SW-3`: a zero balance, ten passes, then swept with no sweep.
- A whole-balance target whose group has recorded parts. A zero `sweepable` settles the group by those parts
  (`finish_group`, `src/sweeper.rs`).

The block is the detection height of that pass (A3). It MUST be at or above the **floor** of the address and token:
the newest block, over every group and every target of that address and token, of

- any deposit, whether live, in review or failed;
- any recorded sweep;
- any accepted burn.

Below the floor the check is **not yet**. So a zero from before a deposit can't count, and a balance from before
another group's sweep or burn can't either. Being recent, the block is also served by non-archive nodes; publicnode
refuses archive state with a 403. A read that fails, or two reads that differ, count as no pass and settle nothing.

**Token deposits with no block.** This is about `erc20_deposits` only: the block column was added there, and native
deposits have none and need none, since no balance read settles them (`REQ-SW-3` is for tokens). Token deposits stored
before that column existed have a `NULL` block, and so do rows the SQLite import writes today (`src/sqlite_import.rs`).
They can't raise the floor. Nothing else stands in for them: the cursor can move back (`POST /evm/block_number`, a
replay, the gap scan's `--set-cursor`), so it is no bound. Instead:

- A row **needs a block** only while its status is `detected`, `needs_review` or `failed` and it has no recorded
  sweep and no accepted burn. Those are the rows A5's floor counts. A settled row (`swept`, whether by a sweep, by
  `REQ-SW-3`, or before the `sweeps` table existed) never needs one, and is never touched by the backfill. A row that
  needs a block keeps needing it if it goes back to `detected` (an operator's retry, or a CCTP release), so the hold
  depends on that rule, not on the row's status at one moment.
- A **backfill command**, which can be rerun, fills each such row's block number and block hash from a receipt both
  readers of one pair agree on (A4), found by the row's transaction hash. It runs before `agreement` turns on for a
  network, and again after every import.
- When neither reader has the receipt (the hash-to-block index can be pruned), the row keeps its status, and the
  alert `deposit_block_unknown` names it. A `detected` row goes to review; a settled row is never sent there. The
  **exit** is the same command, given a block for that named row by an operator: it fills the row only when both
  readers return that row's log (found by transaction hash and log index) in that block, from `eth_getLogs` over that
  one block. The two logs must match whole, as in A3, `blockHash` included; the agreed `blockHash` is the one stored.
  Pruned nodes usually still serve a block's logs.
- While a row that needs a block has none, A5's `REQ-SW-3` path and A6's shortfall check are **not yet** for that
  address and token, and the alert `deposit_block_unknown` is raised for it, so the hold is never silent. No `REQ-SW-3` zero counts
  there, and no owed-mode sweep or burn goes ahead.
- Whole-balance sweeps use neither check, and still go ahead. Their group then settles by its recorded sweeps on a
  later zero balance (A5's second path, `finish_group`). The hold doesn't stop that, and needn't: `finish_group`
  settles only rows that have a recorded sweep, never a row with no block and no sweep.

Otherwise a reader with a head days too low, and an honest archive partner, could agree on a zero from before such a
deposit for ten passes, and mark it swept with its funds still on the address.

## A6: everything else that records something (`REQ-AG-6`)

- **The offline gap scan** (`evmhot-gapscan --apply`, `src/gapscan.rs`) stores deposits, queues webhooks and moves the
  cursor. It scans token logs only, filtered by holder, and never fetches whole blocks. Under `agreement`:
  - Its top block `B` is at most the agreed detection height (`min(head₁, head₂) − offset`). A `--block` above that is
    refused. Today `B` defaults to one reader's head minus the offset.
  - Both readers run the same holder-filtered log queries, and their logs are compared whole, as in A3.
  - For every block that holds a log it would store, both readers return the same header hash, and each log's
    `blockHash` matches it. Whole blocks are not needed, because the scan stores no native deposits.
  - Its balance prefilter, which skips addresses that hold nothing, skips an address only when both readers read zero
    at `B`. One reader's zero would hide a deposit.
- **Token symbol and name** stay single-reader under `agreement`: read once, cached for ever (`src/monitor.rs`), with
  `UNKNOWN` when the read fails. Both webhooks carry the symbol as `token_symbol`. It is display only: a consumer MUST
  key money by `token_address` and `token_decimals`, never by the symbol. §12 lists it. The one place a symbol can
  refuse something, `verify_transfer`'s symbol check, needs two readers (below).
- **Token decimals** are read once and cached for ever (`src/monitor.rs`). Today a failed read falls back to
  18 decimals. Both webhooks carry `token_decimals`, and a consumer that scales by it would credit the wrong amount.
  Under `agreement`, the configuration MUST give the decimals of every admitted token, as a map keyed by token
  address like `min_deposits`: `token_decimals = { "<address>" = <n> }`. A network with an admitted token that has no
  entry is refused at load. Tokens are admitted by a list that can't be empty, so every network has the map. evmhot
  then reads no decimals from the network at all, and there is no fallback.
  - The sweeper's own fallback to 18, for a symbol stored as `UNKNOWN`, which feeds `deposit_swept`, uses the
    configured decimals instead.
  - Decimals already stored from a single read before `agreement` was turned on are checked against the configuration
    at startup. A mismatch halts that network's cursor (one cursor per network, so the whole network waits) and its
    sweeps of that token, and raises `rpc_disagreement`. No deposit is dropped, since admission stays by address
    (`REQ-DT-2`).
- **`/evm/verify_transfer`** answers callers that may credit on it. It uses the network's pass pair (A2). Under
  `agreement`, a success needs both readers of that pair to agree, as in A4, on:
  - the transaction's receipt (block hash, status, and the whole log for a token transfer);
  - for a native transfer, the transaction itself (`from`, `to` and `value` from `eth_getTransactionByHash`) at the
    agreed block hash. A native success rests on `to` and `value`, which no receipt or log carries.

  The receipt's block must be at or below the detection height (A4's wait). A missing receipt is **not yet**, for
  native transfers too, even when both readers agree they have no such transaction: "not found" depends on timing, so
  it is never an error; today a native check can succeed with no receipt (`src/lib.rs`). The token symbol check, when
  the caller sends `token_symbol`, needs both readers too: a mismatch only one reader reports is **not yet**, never an
  error.

  The same holds for **every** answer, success or error. An error (a reverted status, no matching `Transfer` log, a
  `to` or `value` that doesn't match) needs both readers to agree on the facts behind it, on a receipt at or below the
  detection height. Anything else answers `200 {status: "pending", message}`: one reader alone, readers that disagree
  (which also moves the pair, as in A2), a receipt above the detection height (A3), or no receipt. Today's early returns on one endpoint's answer
  don't survive under `agreement`. One reader can't turn a real transfer into an error, nor a false one into a
  success. That is a third shape, beside
  today's `{status: "success", …}` and `{status: "error", …}` (§9.1): a contract change. Callers must handle it by
  asking again later, never by crediting or refusing.
- **The shortfall check** (`balance_shortfall`, `src/sweeper.rs`) is not liveness only. A reader that reads the
  balance too high hides a real shortfall. The sweep then pays this group's owed amount out of funds kept for deposits
  in review or failed, and the transfer succeeds on chain. Under `agreement`, a sweep in owed mode goes ahead only when
  both readers of the pass pair read a balance at or above what is owed, at the same block. That block is **A5's**:
  the detection height of the pass, at or above the floor of the address and token, with no row on it that needs a block and has none (A5).
  Otherwise the check is **not yet**. The floor spans every group because what is owed does: every live group of the address and token, plus the
  deposits in review or failed (`REQ-SW-14`). Under `per_transfer`, each deposit is its own group. Take a sibling
  deposit swept or burned at block Y by one pair, and another pair reading at X < Y. The balance at X still holds the
  sibling's funds, while what is owed already leaves them out. If the
  readers don't agree, the check is **not yet**, and no sweep is sent this pass. A shortfall both readers agree on goes
  to review as today.
  - The same rule and floor apply to the shortfall check before each burn (`src/sweeper_cctp.rs`). A `cctp_burn`
    target is `per_transfer` (`REQ-SW-6`), so it is always in owed mode.
- **The allowance read before a burn** (`src/sweeper_cctp.rs`) still comes from one reader. A low reading costs an
  extra `approve`; after two accepted approvals that still read low, the deposit goes to review (`MAX_SHORT_APPROVALS`).
  A high reading makes the burn revert. A reverted burn records a failure and is retried, up to `MAX_SWEEP_RETRIES`;
  after that the deposit is failed (`src/sweeper.rs`). So a reader that keeps reading high ends in failed, not in
  endless retries. Either way the cost is liveness and gas, not money, and the alerts of `REQ-OB-4` show it.
- **The pre-burn configuration reads** of `REQ-SW-16` (both `localDomain`s, the minter, the burn limit, the local token
  and the minimum fee) decide whether a burn is sent to the right place. Under `agreement` both readers MUST return the
  same values. A difference is a `cctp_config` stop, as a mismatch is today.
- **The mint lookup** of `REQ-SW-18` (`usedNonces` and the `MessageReceived` search) decides that a mint passed. It is
  under A4: two readers, the same logs. The attestation API is one source by design; the mint it attests is checked by
  receipt. `expirationBlock` only steers whether to relay or re-attest. A wrong value costs a relay that reverts.
  - The search's top block is the destination's agreed detection height (A3), not one head minus the offset, as in
    `destination_detection_height` (`src/sweeper_mint.rs`) today.
  - Its progress mark (`next_from`) moves only over a range for which both readers returned the same logs. Otherwise
    one high head would let the mark pass blocks not yet produced, where both readers answer empty. The mint would then
    be missed until a restart, with only `cctp_unminted` to show it.
- **The re-attest decision** (`src/sweeper_attest.rs`) compares `expirationBlock` with the destination's head. It only
  steers, but it uses `min(head₁, head₂)` on the destination, as for the burn's destination head (A3), so that every
  head in evmhot follows one rule. The offset is not taken off; `REATTEST_MARGIN_BLOCKS` still applies.

These reads only steer evmhot's next action, and need no agreement:
- gas estimates and fee data;
- nonce reads for signing (a wrong nonce makes a transaction fail; the verdict that a nonce is *used* is under A4);
- the faucet's balances and top-ups;
- `expirationBlock` (above);
- `eth_sendRawTransaction`: the same signed bytes are safe to send to any endpoint.

The head is **not** among them: it sets the detection height, the finality checks, the window block counts and the
mint search (A3). Every head evmhot reads, on either network, follows A3's rule, the re-attest decision's included.

## A7: the alert (`REQ-AG-7`)

With `agreement = true`, evmhot raises `rpc_disagreement` when a network's cursor has not moved for 10 minutes **for
any reason**: not yet, disagreement, or failed reads. It repeats hourly while the cursor stays stuck. The alert names:

- the network and the range;
- the operators of the last pair;
- what failed: the head, the logs, the blocks, or the calls themselves.

It is raised the same way, per intent, when a receipt check of A4 has gone 10 minutes without two readers agreeing,
and per network when a reader of the pass pair trails by more than 10 minutes while the cursor still moves (A2, "A
head that trails").
Detection never falls back to one reader. This alert works without `REQ-OB-1`'s lag metric, which is still not built.

## A8: cost

All figures are per reader pair, on free public endpoints (publicnode: 1,200 requests a minute per caller IP):

- **Token logs** double, at least. Each reader splits by its own cap, by halves (`REQ-DT-11`), once every endpoint of
  that operator has refused a range. So each refused range costs one call per endpoint of the operator. With one
  endpoint per operator, a reader capped at 50 blocks against a 500-block chunk costs about 31 calls (15 refused,
  16 served), where an uncapped one costs one.
- **The gap scan** (A6) doubles its log queries, and adds one header read per reader for every block it stores from.
- **Native blocks** double: every block, fetched twice.
- **Heads** add one call per reader per pass.
- **Receipts** double, every pass, for every hash of every open intent, including the 5,000-block / 10,000 s watch after
  review.
- **Settling balance reads** (A5) double.

The rotation over at least three operators per network spreads this load. Its measured cost, against each provider's
limit, is a check in the TEST canary (A9).

## A9: rollout

1. Build behind `agreement = false`, with red tests:
   - one reader inventing a log, withholding a log, and swapping the token;
   - lag;
   - one operator down with two operators configured, and with three;
   - a receipt seen by one reader only;
   - a zero balance seen by one reader only, and a balance too high seen by one reader before an owed-mode sweep and
     before a burn, and a sibling deposit's sweep above the other pair's height (the floor spans every group);
   - a pass pair whose height is below a recorded sweep (the floor);
   - a destination head too high on one reader before a burn, and during the mint search;
   - a landed receipt withheld by one reader before an operator's retry;
   - one reader's head too high, against the cursor and a window's block count;
   - stored decimals that differ from the configuration;
   - a native `verify_transfer` with one reader inflating `value`, a symbol mismatch from one reader, and one reader
     answering "not found" or a reverted status for a real transfer;
   - a token deposit with a `NULL` block and one reader's head days too low, before and after the backfill; a row
     whose receipt neither reader has, and the operator-given block that clears it; a settled row with a `NULL` block
     and no `sweeps` row, which the backfill leaves alone (A5);
   - `verify_transfer` polled with a made-up hash: the pass pair doesn't move; one reader's head stuck low, and one
     trailing but moving: it does, and `rpc_disagreement` is raised (A2);
   - a gap-scan `--apply` with one reader wrong, and a `--block` above the agreed height.
2. Run the backfill on each network (A5) before turning `agreement` on there, and clear any `deposit_block_unknown`.
   Turn it on in TEST with three named operators per network. Run a canary: one Polygon deposit and one Base deposit,
   each detected, swept and settled with agreement on. Record the request counts per operator.
3. Turn it on in production through a normal release.
4. The startup log lists each network's operators, beside the client routing line.

## SPEC edits once ruled

- New §6.x "Agreement", with `REQ-AG-1` to `REQ-AG-7` as above.
- `REQ-CF-1`: the known keys `agreement`, `rpc_operators` and `token_decimals`.
- `REQ-DT-11`: the sentence "the offset floor makes that unlikely, and F-002b's two-node agreement answers it" becomes
  a reference to `REQ-AG-3`, and its bisection rule becomes per reader.
- `REQ-DT-7`: the detection height under `agreement` (A3).
- `REQ-DT-8` (not built): the minimum of both readers' finalized or safe block.
- `REQ-SW-14` and `REQ-SW-15`: the shortfall rule of A6, with A5's floor, for sweeps and burns.
- `REQ-SW-18`: the mint lookup under A4, and the destination head of A3.
- §8, both webhooks: `token_decimals` comes from `token_decimals` in the configuration under `agreement`.
- `REQ-CF-2`: failover is per operator, inside a reader (A2).
- `REQ-SW-3`: a pass counts only with two readers at the A5 block.
- `REQ-SW-5` and `REQ-SW-13`: every receipt waits for the detection height and two readers (A4). That covers the
  no-receipt verdict, the retry gate and the window block counts, not only burns.
- `REQ-SW-16`: "at least two RPC endpoints" becomes "at least two operators" under `agreement`, and the pre-burn
  reads must agree.
- §9.1 `verify_transfer`: the third answer, `{status: "pending", message}` (A6).
- `REQ-SW-17`: its two reads come from two operators under `agreement`.
- `REQ-OB-4`: the alert kinds `rpc_disagreement` and `deposit_block_unknown`.
- §12, "What this version does not protect": the single-reader allowance read and token symbol of A6, and two
  operators failing together.

## Open questions for the owner, each with the default that applies if unanswered

1. **Operators named in the templates, at least three per network**, with the domain rule as the fallback elsewhere
   (A1). Default: yes.
2. **Stop detection on disagreement** (A3). Default: stop and alert, never fall back to one reader. The alternative is
   to record the deposit flagged `unconfirmed` and hold its sweep. That keeps deposits visible, but lets a wrong
   operator put entries in the store.
3. **10 minutes before `rpc_disagreement`**, then hourly (A7). Default: yes.
4. **Native deposits read twice in full** for now (A3), and local header and `transactionsRoot` verification later.
   Default: yes. Reading twice is safe; local verification only lowers the cost.
