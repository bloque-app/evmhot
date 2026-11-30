-- F-005 (amendment 0008, REQ-SW-16 to REQ-SW-19): the store for cctp_burn targets.
-- New tables only, so every row written before this migration stays valid.
-- Mirrored for Postgres in src/db/postgres_schema.sql.

-- The route of a deposit, fixed when its first sweep is planned (REQ-SW-19).
-- `cctp_burn`: the token's cctp_burn target serves the registration; `others`: its
-- `others` target does. For `cctp_burn` the target's keys are kept as a canonical
-- JSON snapshot, which is what the startup check compares a changed configuration
-- against (a part carries its own copy of what finishing it needs).
CREATE TABLE deposit_routes (
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  token_address TEXT NOT NULL,
  route TEXT NOT NULL CHECK (route IN ('cctp_burn', 'others')),
  target_snapshot TEXT,
  PRIMARY KEY (chain, deposit_key),
  CHECK ((route = 'cctp_burn') = (target_snapshot IS NOT NULL))
);
CREATE INDEX idx_deposit_routes_token ON deposit_routes (chain, token_address, route);

-- The sender verdict of a deposit (REQ-SW-17): decided once, so a split deposit is
-- never half burned and half held. A failed or disagreeing read stores nothing.
CREATE TABLE sender_verdicts (
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  verdict TEXT NOT NULL CHECK (verdict IN ('empty', 'delegation', 'contract')),
  PRIMARY KEY (chain, deposit_key)
);

-- One row per cctp_burn part (REQ-SW-16, REQ-SW-18), from the burn intent to the mint.
-- States: burning (the burn intent is recorded, with the destination head, before it is
-- signed), burned (accepted, in flight), attested, minted, abandoned (the burn never
-- happened).
CREATE TABLE cctp_parts (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  part_index INTEGER NOT NULL,
  amount TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('burning', 'burned', 'attested', 'minted', 'abandoned')),
  burn_intent_id INTEGER NOT NULL REFERENCES sweep_intents (id),
  -- The destination's head, recorded before the burn is signed (REQ-SW-16).
  dest_head INTEGER NOT NULL,
  -- What finishing the part needs, copied from the target when the part is planned.
  token_messenger TEXT NOT NULL,
  message_transmitter TEXT NOT NULL,
  destination TEXT NOT NULL,
  destination_token TEXT NOT NULL,
  mint_recipient TEXT NOT NULL,
  source_domain INTEGER NOT NULL,
  destination_domain INTEGER NOT NULL,
  attestation_url TEXT NOT NULL,
  min_finality_threshold INTEGER NOT NULL,
  max_fee TEXT NOT NULL,
  -- The accepted burn.
  burn_tx_hash TEXT,
  burn_block_number INTEGER,
  burn_block_hash TEXT,
  burned_at INTEGER,
  -- The attestation. A re-attestation replaces message and attestation, and counts.
  message TEXT,
  message_hash TEXT,
  nonce TEXT,
  expiration_block INTEGER,
  attestation TEXT,
  reattestations INTEGER NOT NULL DEFAULT 0,
  -- The passed mint, and its coordinate on the destination (REQ-SW-10).
  mint_tx_hash TEXT,
  mint_block_number INTEGER,
  mint_block_hash TEXT,
  mint_log_index INTEGER,
  mint_amount TEXT
);
CREATE UNIQUE INDEX uq_cctp_parts_burn_intent ON cctp_parts (burn_intent_id);
CREATE UNIQUE INDEX uq_cctp_parts_part ON cctp_parts (chain, deposit_key, part_index) WHERE state <> 'abandoned';
CREATE UNIQUE INDEX uq_cctp_parts_nonce ON cctp_parts (chain, nonce) WHERE nonce IS NOT NULL;
CREATE INDEX idx_cctp_parts_state ON cctp_parts (chain, state);
CREATE INDEX idx_cctp_parts_deposit ON cctp_parts (chain, deposit_key);

-- A part's identity and parameters are set once.
CREATE TRIGGER cctp_parts_fixed
BEFORE UPDATE OF chain, deposit_key, part_index, amount, burn_intent_id, dest_head, token_messenger,
  message_transmitter, destination, destination_token, mint_recipient, source_domain,
  destination_domain, attestation_url, min_finality_threshold, max_fee ON cctp_parts
BEGIN
  SELECT RAISE(ABORT, 'cctp_parts: a part''s identity and parameters never change');
END;

-- The relayer's transactions (REQ-SW-18, REQ-KY-5): sweep intents under REQ-SW-13, one per
-- part. `chain` is the destination network, where the relayer signs.
CREATE TABLE cctp_relay_intents (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  chain TEXT NOT NULL,
  part_id INTEGER NOT NULL REFERENCES cctp_parts (id),
  relayer TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN
    ('pending', 'succeeded', 'failed', 'dropped', 'review', 'review_gone', 'closed_by_operator')),
  tx_hash TEXT,
  nonce INTEGER,
  raw_tx TEXT,
  txs TEXT NOT NULL DEFAULT '[]',
  passes INTEGER NOT NULL DEFAULT 0,
  gone_block INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_cctp_relay_intents_part ON cctp_relay_intents (part_id);
CREATE INDEX idx_cctp_relay_intents_state ON cctp_relay_intents (chain, state);
-- At most one open relay intent per destination: the relayer's nonce belongs to it.
CREATE UNIQUE INDEX uq_cctp_relay_intents_open ON cctp_relay_intents (chain) WHERE state = 'pending';

-- A relay intent never changes its part.
CREATE TRIGGER cctp_relay_intents_part_fixed
BEFORE UPDATE OF part_id, chain, relayer ON cctp_relay_intents
BEGIN
  SELECT RAISE(ABORT, 'cctp_relay_intents: an intent never changes its part');
END;
