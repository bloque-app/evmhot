# Amendment 0009 — sweep windows count seconds as well as blocks

**Status:** applied to `SPEC.md` 0.2.10, built, on the default of the owner's decision form row `d-base-block-time`
(1 Dec): every option but "Discuss first" includes time-based windows; the owner can overrule it there. Base's
detection offset, the row's other half, is a configuration change and waits on the owner's answer.
**Target:** `SPEC.md` 0.2.9
**Date:** 2026-12-01
**Rulings applied:** none new. This keeps the intent of `REQ-SW-13` (amendment 0004) on a chain whose blocks got
faster.
**Rationale in one line:** the two windows of `REQ-SW-13` were sized in blocks for blocks of about 2 s, and Base now
makes a block about every 0.2 s, so on Base they ran ten times shorter than intended.

Base made 10,000 blocks in 2,000 s when measured on 30 Nov, about 0.2 s a block. The review window (64 blocks) is then
about 13 s instead of about 2 minutes, and the watch after review (5,000 blocks) about 17 minutes instead of about
2.8 hours. A shorter review window gives lagging receipt indexing less time to catch up before the deposits go to
review. A shorter watch gives a late receipt less time to arrive before the review is final.

## A1 — a window ends on blocks and on seconds

A window counted in blocks ends only when both hold:

- the block count is reached, as before; and
- at least the window's seconds have passed, measured by the block timestamps of that chain: the timestamp of the
  window's last block (the current head) minus the timestamp of its first block (`eth_getBlockByNumber`).

| Window | Blocks | Seconds | Seconds are |
|---|---|---|---|
| Review: the nonce used with no receipt of ours (sweeps and the relayer's relay intents) | 64 | 128 | 64 × 2 s |
| Watch after review (sweeps) | 5,000 | 10,000 | 5,000 × 2 s |

Taking both means no chain's window is shorter than it was. A chain with 2 s blocks (Polygon) behaves as before. On
a chain with faster blocks the seconds decide; on a slower one the blocks do.

The timestamps are read only once the block count is reached. If either read fails, or the endpoint does not serve
the block, the window does not end that pass and the failure is logged: a window never closes early because a read
failed. The injectable clock is not used, because it is not tied to the chain's own time, and the chain's own
timestamps are what the node that answers for the nonce agrees with.

The seconds are constants, not configuration.

## A2 — checked and left alone

Other counts in the sweeper and relayer, and why they stay:

- `REPRICE_AFTER_PASSES` (10) counts passes, which are paced by the poll interval in seconds, not by blocks.
- `STUCK_AFTER_SECS` (30 minutes) is already in time.
- `REATTEST_MARGIN_BLOCKS` (100) is compared with the expiry block that Circle reports for the destination chain. It
  has no time meaning in `SPEC.md`, so it is not changed here.

## Identifier ledger

| Action | Identifiers |
|---|---|
| New | none |
| Revised | `REQ-SW-13` (the 64-block review window and the 5,000-block watch also need 128 s and 10,000 s of block time) |
| Withdrawn | none |
