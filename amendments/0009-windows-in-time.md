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

Block times measured on 1 Dec, over 10,000 blocks each:

| Network | Block time | Review window (64 blocks, 128 s) | Watch after review (5,000 blocks, 10,000 s) |
|---|---|---|---|
| Base | about 0.2 s | 64 blocks last about 13 s, so the 128 s decide: about 640 blocks | 5,000 blocks last about 17 minutes, so the 10,000 s decide: about 50,000 blocks |
| Polygon | about 1.5 s | 64 blocks last about 96 s, so the 128 s decide: about 85 blocks | 5,000 blocks last about 2.1 hours, so the 10,000 s decide: about 6,667 blocks |

Both windows were sized for 2 s blocks (about 2 minutes and about 2.8 hours). Neither chain runs at 2 s, so the seconds
bind on both, and **production on Polygon changes with this amendment**: its review window grows from 64 to about 85
blocks and its watch from 5,000 to about 6,667 blocks. That is the intended floor of about 2 minutes and about
2.8 hours, and it is the only change on Polygon. A shorter review window gives lagging receipt indexing less time to
catch up before the deposits go to review. A shorter watch gives a late receipt less time to arrive before the review
is final.

## A1 — a window ends on blocks and on seconds

A window counted in blocks ends only when both hold:

- the block count is reached, as before; and
- at least the window's seconds have passed, measured by block timestamps of that chain: the timestamp of the latest
  block minus the timestamp of the window's first block (`eth_getBlockByNumber`).

| Window | Blocks | Seconds | Seconds are |
|---|---|---|---|
| Review: the nonce used with no receipt of ours (sweeps and the relayer's relay intents) | 64 | 128 | 64 × 2 s |
| Watch after review (sweeps) | 5,000 | 10,000 | 5,000 × 2 s |

Taking both means no chain's window is shorter than it was. On a chain with blocks faster than 2 s the seconds
decide; on a slower one the blocks do.

The timestamps are read only once the block count is reached. The latest block is fetched once, by its tag, and its
own number and timestamp are used, because asking for the head by number can return null on a load-balanced RPC. A
null answer, an error, or a latest block that is not yet 64 (or 5,000) blocks past the start counts as a failed read.
The start block's timestamp is kept in memory, by intent and start block, so it is read once; nothing is stored, and
there is no migration. The injectable clock is not used, because it is not tied to the chain's own time.

The seconds are constants, not configuration.

### A1a — when a timestamp cannot be read

A failed read never closes a window early, and it does not keep one open for ever:

- the window stays open that pass, and the failure is logged;
- once the blocks passed are 2 times the window's blocks (128 for the review, 10,000 for the watch) and reads still
  fail, evmhot raises `EVMHOT_ALERT kind=sweep_stuck` for that intent, then hourly while it persists. `sweep_stuck`
  is the closest existing kind: an intent that cannot move on;
- once the blocks passed are 10 times the window's blocks (640 for the review, 50,000 for the watch), the window ends
  on blocks alone. On Base that is the same length as the seconds floor, so the fallback never shortens its window.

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
| Revised | `REQ-SW-13` (the 64-block review window and the 5,000-block watch also need 128 s and 10,000 s of block time; the bounds on an unreadable timestamp) |
| Withdrawn | none |
