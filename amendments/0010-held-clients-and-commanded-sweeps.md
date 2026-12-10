# Amendment 0010 — held clients and commanded sweeps

**Status:** A1 to A5 and A7 applied to `SPEC.md` 0.2.12 and built by F-006 (first pull request). A6 applied to
`SPEC.md` 0.2.13 and built by F-006's second pull request. A8 is a proposal, not ruled, and is not built.
**Target:** `SPEC.md` 0.2.11
**Date:** 2026-12-10
**Rulings applied:** R20, R21 (`notes/RULINGS.md`).
**Rationale in one line:** a client that settles deposits itself needs its deposits held in their deposit addresses
until it says where each one goes, among destinations that evmhot's configuration allows, and needs to see them.

Today a token deposit is swept as soon as it is detected, to its token's target (`REQ-SW-2`), and the only way to keep
it in place is a `hold` target, which holds every registration's deposits of that token (`REQ-SW-6`). A client of
evmhot that decides per deposit where the funds go (a payment, a return to a reserve) needs three things evmhot does
not have:

1. its deposits held, whatever their token's target says, and only its deposits;
2. a list of its deposits and their state, under an authentication that is its own; and
3. a way to have one held deposit swept to one destination it chooses, among destinations the configuration lists.

## A1 — clients

The chains file gains top-level `[clients.<name>]` tables. A client is named by `[a-z0-9_-]{1,32}`.

```toml
[clients.example]
url = "https://client.example.invalid/evmhot/deposits"   # the registrations it owns: origin and exact path
secret_env = "EVMHOT_CLIENT_EXAMPLE_SECRET"              # env var holding the shared HMAC secret
hold_senders = ["0x2222222222222222222222222222222222222222"]  # optional

[clients.example.destinations.polygon]                   # a configured network's name
"0x3c499c542cef5e3811e1192ce70d8cc03d5c3359" = ["0x1111111111111111111111111111111111111111"]
```

- `REQ-CL-1` A registration **belongs to** a client when its webhook URL matches the client's `url` as a `cctp_burn`
  client is matched (`REQ-SW-19`, amendment 0008 A1a): the same normalized origin and exactly the same path. A
  registration belongs to at most one client. The load MUST fail when two clients have the same `url`, or when a
  client's `url` is also a client of a `cctp_burn` target.
- `REQ-CL-2` The load MUST fail when `secret_env` is missing or names a variable that is unset or empty at startup.
  The secret is read once, kept in memory only, and never logged, stored or returned.
- `REQ-CL-3` Every entry of `destinations` and `hold_senders` MUST parse as a 20-byte address; the load fails
  otherwise. A `destinations` key MUST be a configured network and its token keys MUST be in that network's
  `allowed_token_addresses`. A destination MUST admit its token: the load fails when it is the address of a target
  that `admits_only` another token (`REQ-SW-8`). Addresses are compared as 20-byte values, never as strings, prefixes
  or suffixes.

## A2 — a client's deposits are held

- `REQ-CL-4` A token deposit of a registration that belongs to a client MUST NOT be swept unless the client commands
  it (A6). It is detected and its `deposit_detected` webhook is delivered as before (`REQ-WH-1`). It is never routed
  to its token's target, never planned under a `cctp_burn` target or its `others`, and its `deposit_swept` is never
  delivered to any target's notify URL (`REQ-WH-10`). A deposit held this way is **held**.
- Native-coin deposits are outside the hold: they keep `REQ-SW-2`. A client receives tokens; the native coin at a
  deposit address is gas.
- Taking a client out of the configuration ends the hold of its deposits that have no release (A6): they are routed
  to their token's target from the next pass. A deposit with a release keeps it, whatever the configuration says.

## A3 — senders that are never released

- `REQ-CL-5` A held deposit whose stored sender equals an entry of its client's `hold_senders` MUST go to
  `needs_review` with kind `held_sender`, with the marker `EVMHOT_ALERT kind=held_sender` (`REQ-OB-4`). It is never
  released by a client (A6); only an operator acts on it (§9.2). No `deposit_swept` is sent for it.

This is not a list of permitted senders (§1.3): no sender is admitted by it. It names senders whose deposits into a
client's addresses are someone's error, such as a reserve paying a deposit address, and keeps them from being sent on.

A deposit below its token's detection minimum is never stored (`REQ-DT-4`), so it is never held, listed, alerted on
or released. A transfer of a dust amount from an address that looks like a real one (address poisoning) leaves no
trace a client could act on.

## A4 — client authentication

Every client route (A5, A6) is signed with the client's secret. A request carries:

| Header | Value |
|---|---|
| `X-Evmhot-Client` | the client's name |
| `X-Evmhot-Timestamp` | Unix time in seconds, as a decimal integer |
| `X-Evmhot-Signature` | lowercase hex of HMAC-SHA256(secret, the string to sign) |

The HMAC key is the secret's UTF-8 bytes exactly as configured. A secret that looks like hex is not decoded: a
64-character hex secret is a 64-byte key.

The string to sign is four lines joined by `\n` (no trailing newline):

```text
METHOD
path_with_query
timestamp
hex(sha256(body))
```

`METHOD` is uppercase. `path_with_query` is the request target exactly as sent on the request line: the path, and
`?` and the query when there is one, byte for byte, with no decoding, re-encoding or reordering of parameters.
`timestamp` is the header's value exactly. The last line is the lowercase hex SHA-256 of the body's bytes; an empty
body hashes to `e3b0c442…b855`.

- `REQ-CL-6` evmhot MUST answer `401` when a header is missing, the client is unknown, the client named in the path
  is not the header's, the timestamp is more than 300 s from evmhot's clock either way, or the signature does not
  match. The signature is compared in constant time. The response does not say which check failed.

Test vectors, with the secret `evmhot-test-vector-secret-not-for-use` (UTF-8) and the timestamp `1765350000`:

| Request | sha256(body) | Signature |
|---|---|---|
| `GET /evm/clients/rutent/deposits?status=held&limit=2`, empty body | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` | `dda3c68657324511ca9f0194699cc7a7f5321acfa23c8bda891de8909e52be3d` |
| `POST /evm/sweep`, the body below | `4cc7066b85ebc349d9b8c7598e0515a8bfcfd8f649354f85e5474a70094f62c8` | `23f06c235df32d3cf462624733b900a695aa5a44620238caa2861e4abdb8fed0` |

The `POST` body of the vector, exactly, with no trailing newline:

```json
{"operation_id":"op-1","registration_id":"r-1","deposit_id":"polygon:0xab:3","to":"0x1111111111111111111111111111111111111111","amount":"5000000"}
```

A replay inside the window reads the same list again (A5) or meets an existing operation (A6), so the window needs no
nonce.

## A5 — the list of a client's deposits

`GET /evm/clients/{client}/deposits?status=held|releasing|swept|review|all&limit=N&cursor=C`

- `REQ-CL-7` evmhot MUST answer `200 {deposits, next_cursor}` with the client's token deposits on every network, oldest
  first, in the order they were recorded. `status` defaults to `held`; `limit` defaults to 100 and is at most 500;
  `cursor` is the `next_cursor` of the previous page, opaque to the client. `next_cursor` is `null` on the last
  page. An unknown `status`, a `limit` outside 1 to 500 or a malformed `cursor` is `400`.
  A cursor pages one reading of the list. A deposit recorded while a client pages may take a place before its
  cursor, so a client that polls MUST start each poll without a cursor.

Each deposit:

| Field | Meaning |
|---|---|
| `id` | `{chain}:{tx_hash}:{log_index}`, the `deposit_id` of its webhooks |
| `registration_id`, `address` | the registration and its deposit address |
| `chain`, `chain_id` | the network |
| `tx_hash`, `log_index` | the inbound transfer; the log index is block-level |
| `block_number`, `block_hash` | the transfer's block; `null` for deposits recorded before this amendment |
| `from_address` | the stored sender; `null` when none was stored |
| `token_address`, `token_symbol`, `token_decimals` | the token; `token_decimals` is `null` when unknown |
| `amount` | in the token's minor units, a decimal string |
| `status` | `held`, `releasing`, `swept` or `review` |
| `review_kind` | for `review`: `held_sender`, a kind of §6.6, or `failed`; otherwise `null` |
| `release` | `null`, or the release (A6): `{operation_id, to, amount, requested_at, sweeps}`, where `sweeps` are the `deposit_swept` 1.0.0 entries recorded so far |

`held` is a held deposit with no release; `releasing` has a release and is not yet swept; `swept` is swept; `review`
is in `needs_review` or `failed`.

## A6 — commanded sweeps

`POST /evm/sweep`, signed (A4), body `{operation_id, registration_id, deposit_id, to, amount}`.

- `REQ-CL-8` evmhot MUST record a **release** of the deposit to `to` and answer `202` with the release, when every check
  below passes, in this order:

| Check | Answer |
|---|---|
| The signature (A4) | `401` |
| The body: every field a string; `operation_id` of 1 to 128 characters from `[A-Za-z0-9._:-]`; `to` an address; `amount` a decimal integer | `400` |
| `deposit_id` is a recorded token deposit of `registration_id`, and the registration belongs to this client | `404` |
| `operation_id` already recorded for this client: with the same body, `200` and that release; with another body | `409` |
| The deposit already has a release under another `operation_id` | `409` |
| The deposit is `held`: not in review, not failed, not swept, and its sender is not in `hold_senders` | `422` |
| `amount` equals the deposit's amount exactly | `422` |
| `to` is in the client's `destinations` for the deposit's network and token | `422` |
| The store's write queue has room | `503` |

  A `422` body names the check that failed in `error`. A release is never changed or withdrawn by a client.
- `REQ-CL-9` A released deposit MUST be swept on its own (as `per_transfer`, `REQ-SW-15`) to its release's `to`, by a
  token transfer, with sweep intents and review as any sweep (§6.6). When `to` is a `transfer` target of the token,
  that target's `min` and `max` apply (`REQ-SW-7`) and a release below its `min` is `422` at the request. Its
  `deposit_swept` goes to the registration's webhook URL only, never to a notify URL.
- The release is stored, so a restart or a change of configuration never changes where a released deposit goes.
- While a release is open, no sweep that takes the address's whole balance of the token, and no `cctp_burn` sweep
  that would spend the released amount, is sent.
- A released deposit with no recorded sender goes to review as `no_sender`, as for any `per_transfer` target.

## A7 — identifiers and surface

`SPEC.md` gains the area `CL` (clients), §6.8 for A1 to A3 and A6, and the client routes in §9.3. §12 adds what this
does not protect: any caller on the internal network can register an id with a client's URL (as with any URL,
`/register` being unauthenticated), and its deposits are then that client's, held and listed to it.

## A8 — refund to the sender (proposal, not ruled, not built)

A client asked for a release to the deposit's own sender: `to: {"origin": true}` in place of an address. evmhot would
send to the stored sender, and refuse when no sender is stored or the sender has code (a contract, a 7702-delegated
account or a Safe may not be able to move what it receives). Sending funds to a party is a payout, which §1.3 places
outside evmhot. It waits on the owner's ruling (decision form row `a-refund-to-origin`). Until then a refund before a
sweep is an operator's incident, never a client's request.
