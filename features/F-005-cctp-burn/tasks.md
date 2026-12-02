# F-005 tasks

- T-005-01 Config: the `cctp_burn` kind, its keys, its clients and `others` (`REQ-SW-19`) and load-time checks; the
  pre-burn reads and `cctp_config`. Route stored per deposit; hold release per route; `.invalid` examples.
- T-005-02 Store: routes and sender verdicts, parts in flight (burn, message, nonce, expiry, attestation, relay and
  mint parameters), relay intents; refuse a config that drops or edits a target with parts in flight.
  Postgres and SQLite migrations, plus the importer.
- T-005-03 Fake chain: messenger, transmitter, minter, attestation and re-attestation stub.
- T-005-04 Source leg: the on-chain allowance check, approval and burn intents, the burn receipt check, and acceptance
  at the detection height.
  Store a route only when a sweep is actually planned, never for a deposit merely held under `others = "hold"`.
  Call `abandon_cctp_part` when a part's deposit fails or its burn intent ends without a burn (a revert at or below
  the detection height, never signed, or a final review that never showed a receipt), so it stops counting as
  committed. A burn whose receipt is a success but fails the check is `landed` instead: committed, never abandoned
  automatically (INV-5); only an operator's resolution, not built yet, may change it.
- T-005-05 Parts in flight in what a deposit is owed, in the reservation and in `REQ-SW-3`; the `burned` state.
  Every part but an abandoned one counts as paid, `landed` included. `burned` is a stored deposit status: nothing
  left to burn and every part burned, attested or minted. A burned deposit leaves the sweeper's plan, which
  releases a whole-balance `others` sweep at its address; nothing but its mints moves it on (T-005-10 marks it
  swept with its `deposit_swept`; T-005-08 records each mint on its part, never as a sweep, so no amount is paid
  twice). A deposit whose only cover is a `landed` part stays where it is, for an operator.
- T-005-06 Sender check: two endpoints, one stored verdict, 7702; `contract_sender` and `sender_unchecked`.
- T-005-07 Attestation client: timing, 404 and empty answers, the 5-minute 429 pause, re-attestation. Done
  (`attestation_client.rs`, `sweeper_attest.rs`): a part's first poll is 10 minutes after its stored `accepted_at`,
  so no migration; a `Malformed` or foreign answer is logged and retried (no alert kind exists); a message within
  100 destination blocks of a non-zero `expirationBlock` is re-attested, and a refusal only logged.
- T-005-08 Mint lookup and the coordinate between `MessageReceived` logs; batched relays by others. Done
  (`sweeper_mint.rs`): the mint the API reported (kept in memory from the answers the attestation leg already
  reads; no extra request), then `usedNonces` and `MessageReceived` by nonce in ranges of 1,000 blocks from the
  burn's `dest_head` to the destination's detection height (at most 10 ranges per part per pass); an unused nonce
  is left `attested`. A mint passes only at or below that height, and its body must match the part's in every
  field the burn fixed (`expirationBlock` and `feeExecuted` may differ: an earlier attestation of the nonce may be
  relayed); the recorded amount is what was minted, the burn less the fee executed (never short while `max_fee` is
  0). The destination's `block_offset_from_head` is passed with its provider.
  - [x] A minted part's amount is never paid twice: the mint and its coordinate are recorded on the part
    (`record_cctp_mint`), never as a row of `sweeps`, so a `cctp_burn` deposit's sweep record is its minted parts
    and `remaining_owed` counts each part once. A deposit with both a recorded sweep and a part not abandoned is
    refused there (an error, not an amount). T-005-10 builds `sweeps[]` from the minted parts.
  - Moved to T-005-10: a `burned` deposit whose every part is minted moves to `swept`. Marking it swept with no
    outbox row would break `REQ-WH-7`, and its only webhook is `deposit_swept` 1.1.0, which is gated (`REQ-WH-12`).
    Until then such a deposit stays `burned`, settled by its mints, and its every-part-minted moment is logged.
- T-005-09 Relayer (faucet index 1): the relay loop, relay intents, simulation before signing, per-part backoff and
  `relay_failing`, `usedNonces` and expiry before every resend, re-attestation with a fee bump, and its gas through
  `ensure_gas`. Done (`sweeper_relay.rs`): the loop runs in the destination network's own sweeper (its provider and
  its faucet), only on a network a `cctp_burn` target names as its destination. A simulated revert closes the intent
  `dropped`, unsigned, and the loop takes the next ready part in the same pass. A lost relay (nonce used by another)
  is still rebroadcast and repriced, never re-signed for a message, so the relayer's nonce is consumed; its revert is
  not counted. A relay whose message expired is sent as it is until the source's sweeper records a re-attestation,
  then re-signed.
  - [x] PR #34 review: a part's own failure (stored data that does not decode, a nonce that does not parse, a
    node's deterministic answer to the simulation or gas estimate) closes an unsigned intent `dropped` and backs
    the part off; transport failures wait, and count as the part's after 10 in a row; a signed intent is never
    closed that way. A relay unmined with its nonce free raises `sweep_stuck` once per intent after 30 minutes of
    passes, and is repriced when either fee field is below the estimate; broadcast errors are warned about at most
    every 10 minutes per intent. After 5 mined reverts for its current attestation a part is not relayed again
    until it is attested again or someone relays it (counted from the stored `failed` intents, so it survives a
    restart). A relayer nonce used by a transaction not ours for 64 blocks closes the intent `review`, raises
    `sweep_review` and pauses the relayer on that network until restart. Startup refuses equal `MNEMONIC` and
    `FAUCET_MNEMONIC` only when a `cctp_burn` destination exists (`REQ-KY-2`).
  - [x] The revert cap, the pause on review and the startup guard are in amendment 0008 as revision R1
    (`SPEC.md` 0.2.9, `REQ-SW-18`, `REQ-KY-5`).
  - [x] The watch of a relay intent after review (`REQ-SW-13`, amendment 0009): `review_gone` for 5,000 blocks and
    10,000 s, a late receipt closes it `succeeded` or `failed` and lifts the pause. Left: backoff and failure
    counts are in memory.
- T-005-10 `deposit_swept` 1.1.0: the fields, the top-level `sweep_tx_hash`, the contract test and notify delivery.
  Done (`sweeper_swept.rs`): once per pass, after the mint lookup, each `burned` deposit whose every part not
  abandoned is `minted` is swept. The store's guard (`settle_minted_cctp_deposit`) checks again in that
  transaction: still `burned`, exactly the minted parts the body names, no other part but `abandoned` (a
  `landed` one blocks it), no recorded sweep. The body's `sweeps[]` is the minted parts in part order, each the
  mint (`sweep_target` the mint recipient) with `sweep_network` and `burn_tx_hash`; the top-level
  `sweep_tx_hash` is the first part's burn. The payload carries no version field (1.0.0 had none; 1.1.0 is
  read from the new fields). A transfer deposit's body is the 1.0.0 one, byte for byte. The transfer paths of
  the store refuse a `burned` deposit. No code switch: `REQ-WH-12` gates enabling a target (T-005-12).
  - [x] A `burned` deposit whose every part is minted moves to `swept`, in the same transaction as its
    `deposit_swept` outbox rows (registration and notify URL), its `sweeps[]` built from the minted parts (moved
    here from T-005-08).
  - [x] PR #35 review: a deposit is settled only when its mints add up to its amount (`max_fee` 0 is the only
    case built); that hold, a recorded sweep beside minted parts and a target no longer `cctp_burn` are logged
    as errors at most hourly per deposit, and the deposit stays `burned`. The store's old swept and single
    failed markers carry `status <> 'burned'` in their `UPDATE`, and error when that matched an existing row.
- T-005-11 `cctp_unminted`, then a read-only fork test against the deployed contracts; settle the unverified points
  in `plan.md`. Done (`sweeper_unminted.rs`, `cctp_fork_tests.rs`): once per pass on the source network, each
  `burned` or `attested` part whose burn was accepted 60 minutes ago or more raises `cctp_unminted`, then hourly
  (in memory; a restart raises it again at once), naming the burn, the part, the destination, its age and the
  attestation status: what the API last answered and its `delayReason` for a burned part, `complete` with nonce
  and expiry for an attested one. A `landed` part is not in flight and is left to its operator. A part that
  leaves flight closes the spell with an info line. The fork test (`cargo test --lib cctp_fork -- --ignored
  --nocapture`) is read-only and settles the plan's unverified points but the 429's shape.
  - [x] `cctp_unminted` also covers a part whose nonce is used on the destination but whose mint never passes the
    check (T-005-08): the alert names the transaction and why it does not pass, or that no passing mint was found
    up to the detection height. The `error!` and the hourly `warn!` stay.
  - [~] Seen by the fork test, partly acted on: Base now makes a block about every 0.2 s. The windows in
    `sweeper.rs` (`GONE_BLOCKS_TO_REVIEW` = 64 and `GONE_WATCH_BLOCKS` = 5,000) now also need 128 s and 10,000 s of
    block time (amendment 0009). Each network's `block_offset_from_head` is still counted in blocks, ten times
    shorter in time than at 2 s, and waits on the owner's answer to `d-base-block-time`.
- T-005-12 Rollout gate: consumers confirm 1.1.0. Then a test deposit on Base in the test environment (the owner
  sends it), then production on the owner's yes. The two Base RPC URLs must be different providers: the load-time
  check compares URL strings only, so two URLs that reach the same node (a trailing slash, a key or a vhost apart)
  defeat the sender check's independence.
  T-005-05 is done (parts count as paid; the `burned` state), but the gate stands: no production configuration
  may carry a `cctp_burn` target until it is passed, and the sender check, the mint and `deposit_swept` 1.1.0
  (T-005-06 to T-005-10) come first.
