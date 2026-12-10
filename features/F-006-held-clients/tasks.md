# F-006 tasks

- T-006-01 Config: `[clients.*]`, the URL, address, network, token and admission checks, secrets from the environment
  (`REQ-CL-1` to `REQ-CL-3`). Done.
- T-006-02 Sweeper: hold a client's token deposits before routing; `held_sender` review for a listed sender, compared
  as 20-byte addresses (`REQ-CL-4`, `REQ-CL-5`). Done.
- T-006-03 Store: the transfer's block on token deposits (V8 and the Postgres schema); the client list query on both
  backends. Done.
- T-006-04 HTTP: request signing (`REQ-CL-6`) with amendment 0010's test vectors; `GET /evm/clients/{client}/deposits`
  (`REQ-CL-7`). Done.
- T-006-05 Releases: `POST /evm/sweep` with its checks in order, stored releases (V9), idempotent `operation_id`
  (`REQ-CL-8`). Done (`releases.rs`).
- T-006-06 Sweeper: plan a released deposit on its own to its destination, bounds of a matching `transfer` target,
  `deposit_swept` to the registration only (`REQ-CL-9`); the list's `releasing` and `release`. Done: a release
  is looked up for every detected token deposit, so it outlives its client's removal from the configuration; a
  whole-balance plan of the same token at the address waits while a release is open.
