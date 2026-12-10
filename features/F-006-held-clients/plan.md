# F-006 · Held clients

**Implements:** `REQ-CL-1` to `REQ-CL-9` and the `CL` parts of `REQ-SW-2` and `REQ-OB-4` (amendment 0010; rulings
R20, R21) · `PLAN.md` DEC-3, DEC-6.

## Goal

A client that decides per deposit where its funds go has its token deposits held in their deposit addresses, sees
them through a signed list, and commands each one's sweep to a destination evmhot's configuration allows.

## Scope

Two pull requests.

1. **Hold and list.** `[clients.<name>]` in the chains file, validated at load (`REQ-CL-1` to `REQ-CL-3`); secrets read
   from the environment at startup, never logged (`ClientSecret`'s `Debug` hides it). The sweeper holds a client's
   token deposits before any routing (`REQ-CL-4`), and sends a listed sender's deposit to review with kind
   `held_sender` (`REQ-CL-5`). The monitor stores each token transfer's block (migration V8). The signed
   `GET /evm/clients/{client}/deposits` (`REQ-CL-6`, `REQ-CL-7`).
2. **Commanded sweep.** `POST /evm/sweep` and stored releases keyed on the deposit (migration V9); the sweeper plans a
   released deposit on its own to its destination (`REQ-CL-8`, `REQ-CL-9`); the list's `releasing` and `release`.

## Decisions

- Clients live in the chains file, next to the targets they bypass, so one file says where every deposit goes.
- A client's registrations are found by URL on each request (`list_registration_urls`), not stored: the URL match is
  normalized (`REQ-CL-1`), so a SQL prefix could miss one. The cost is one read of the registrations per request.
- The list's cursor is the row's insertion position: `seq` on Postgres, `rowid` on SQLite. A SQLite `VACUUM` may
  renumber `rowid`; production runs on Postgres.
- Native-coin deposits are outside the hold (`REQ-CL-4`): the native coin at a deposit address is gas.
- The sqlite-to-postgres importer does not carry the new block columns; deposits it copies list a `null` block.

## Not in scope

A release to the deposit's own sender (amendment 0010 A8): not ruled, not built.
