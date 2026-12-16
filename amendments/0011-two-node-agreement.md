# Amendment 0011: two independent nodes agree before evmhot records money

**Status:** proposal, not ruled, not built. `SPEC.md` is unchanged until it is ruled.
**Target:** `SPEC.md` 0.2.15
**Date:** 2026-12-16
**Rulings applied:** R16 (`notes/RULINGS.md`): production runs on public RPC endpoints, and its safety comes from two
independent nodes agreeing on one outcome. R16 has been the rule since 9 Nov. Only the sender check before a burn
(`REQ-SW-17`) follows it today. This amendment says how the rest does (the queue's F-002b).
**Rationale in one line:** a single endpoint that lags, forks or lies can make evmhot record a deposit that never
happened, miss one that did, or mark a sweep settled that wasn't. A second endpoint run by someone else makes each of
those need two failures at once.

## What a single endpoint can get wrong today

The pool (amendment 0006) moves to another endpoint only when a call **fails**. An endpoint that answers wrongly is
believed:

- **A lagging endpoint** answers empty logs for blocks it hasn't indexed. `REQ-DT-11` says so: "the offset floor makes
  that unlikely". When it happens, the cursor passes the block and the deposit is never detected.
- **An endpoint on another fork**, or one that is simply wrong, can return a `Transfer` that is not on the canonical
  chain. evmhot records it, notifies a deposit and tries to sweep money that isn't there.
- **A receipt** from such an endpoint can settle a sweep (`REQ-SW-5`) or a burn that never mined.
- **A balance read of zero** settles a deposit with no sweep after 10 passes (`REQ-SW-3`). A wrong zero marks real
  funds swept.

Each of these records money. Everything else evmhot reads only steers what it does next.

## A1: independent endpoints

A `[[chains]]` table MAY set `agreement = true`. When it does:

- The pool MUST hold endpoints from at least two **independent operators**. Two URLs are from the same operator when
  their hosts share a registrable domain (the public suffix plus one label: `polygon-bor-rpc.publicnode.com` and
  `base-rpc.publicnode.com` are both `publicnode.com`). A config with fewer than two operators is refused at load.
- Every URL in the pool MAY instead carry an explicit operator (`rpc_operators = { "<url>" = "<name>" }`). This covers
  one operator that serves several domains, or a self-hosted node behind a shared domain. An explicit operator wins
  over the domain rule.
- `agreement` is a known key (`REQ-CF-1`). Its default is `false`, so a development setup with one local node keeps
  working. The test and production templates set it to `true` on every network.

## A2: detection agrees on each range

For each range `[a, b]` the monitor processes (`REQ-DT-5`; a single block is the range `[a, a]`):

1. The monitor reads the range as today, from whichever endpoint the pool picks: the **first reader**.
2. It then asks an endpoint from **another operator**, the **second reader**, for the same `eth_getLogs` filter
   (`REQ-DT-2`) over `[a, b]` and for block `b`'s header.
3. The range **agrees** when both readers give the same hash for block `b`, and when they return the same set of
   admitted `Transfer` logs to deposit addresses. Logs are compared by identity (`REQ-DT-2`) together with block hash,
   sender and amount.
4. For **native deposits**, the first reader fetches every block of the range in full, as today. The monitor checks
   that each block's `parentHash` is the previous block's hash. With that chain unbroken and block `b`'s hash agreed,
   both readers hold the same transactions in `[a, b]`, so native deposits need no second full fetch.
5. Only a range that agrees is stored, and only then does the cursor move (`REQ-DT-1`).

If the range does not agree:

- **Lag:** the second reader's head is below `b`, or it answers `null` for block `b`. That is *not yet*, not a
  disagreement. The pass ends there and the range is read again next pass.
- **Disagreement:** a different hash for `b`, or a different set of logs. Nothing is stored and the cursor stays. The
  next pass uses another pair if the pool has one.
- **Alert:** if a network's cursor has not moved for 10 minutes because of lag or disagreement, evmhot raises
  `rpc_disagreement`. The alert names the network, the range, the two operators and which of the two checks failed. It
  repeats hourly while the cursor stays stuck. Detection on that network stays stopped. It never falls back to one
  endpoint.

Cost: one extra `eth_getLogs` and one extra header read per range. Natives cost nothing extra. At the 500-block
catch-up chunk this roughly doubles log queries and adds 1 call in 500 for headers. At the head, one block at a time,
it adds two calls per block.

## A3: settlement agrees on each receipt

Before evmhot acts on any receipt (a sweep, an approval, a burn, a relay or a mint lookup), two endpoints from
different operators MUST return it with:

- the same block hash and status;
- the same logs evmhot reads from it.

This covers `REQ-SW-5`, `REQ-SW-13`, `REQ-SW-16` and `REQ-SW-18`. A receipt seen by only one endpoint, or seen
differently by two, is not acted on that pass, and the intent stays open. Missing agreement does not count toward the
review windows of `REQ-SW-13`: those windows measure the chain, not the endpoints. If the same intent goes 10 minutes
with a receipt that doesn't agree, evmhot raises `rpc_disagreement` (hourly).

## A4: a zero balance agrees

`REQ-SW-3` counts a pass toward its 10 only when two endpoints from different operators both read a zero balance at
the same block (`eth_call` at a block number both readers have). A read that fails, or two reads that disagree, count
as no pass.

## A5: what needs no agreement

These reads only steer evmhot's next action. A wrong answer costs a retry or a refused transaction, not a wrong
record:

- gas estimates, fee data and nonce reads;
- the faucet's balances and its top-ups;
- the head used to pace passes;
- `eth_sendRawTransaction`. The same signed bytes are safe to send to any endpoint.

The sender check of `REQ-SW-17` already reads two endpoints. Under `agreement` it uses two operators. Circle's
attestation API is one source by design (`REQ-SW-18`), and the mint it attests is checked by receipt under A3.

## A6: rollout

1. Build behind `agreement = false`. Then turn it on in TEST with at least two operators per network, and run a
   canary: one Polygon deposit and one Base deposit, each detected, swept and settled with agreement on.
2. Turn it on in production after the TEST canary, through a normal release.
3. Each network's pool lists its operators in the startup log, beside the client routing line.

## Open questions for the owner, each with the default that applies if unanswered

1. **Independence by registrable domain, with an explicit operator as override** (A1). Default: yes. The alternative
   is to require an explicit operator for every URL.
2. **Stop detection on disagreement** (A2). Default: stop and alert, never fall back to one endpoint. The alternative
   is to record the deposit flagged `unconfirmed` and hold its sweep. That alternative keeps deposits visible, but
   gives a wrong endpoint a way to put entries in the store.
3. **10 minutes before `rpc_disagreement`** (A2, A3). Default: 10 minutes, then hourly.
