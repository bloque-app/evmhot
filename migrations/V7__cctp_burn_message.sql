-- F-005 T-005-04 (amendment 0008 A2, REQ-SW-16, INV-5), two additive changes to cctp_parts:
--
-- 1. `burn_message`: an accepted burn keeps the message its MessageSent log carried, as the
--    source network emitted it. Nullable: a part has one only once its burn is accepted.
-- 2. A sixth state, `landed`: a burn whose receipt is a success but fails the burn check. Its
--    funds left the address, so it stays committed and is never abandoned automatically;
--    only an operator's resolution may change it.
--
-- SQLite cannot widen a CHECK in place, so the table is rebuilt, every row copied as it is,
-- ids included. Foreign keys are enforced, and cctp_relay_intents references cctp_parts, so it
-- is set aside first and made again last, exactly as V6 made it, with its rows: no row is
-- ever without its parent. The indexes and triggers of V6 are made again. The migration runs in
-- one transaction: it lands whole or not at all.
-- Mirrored for Postgres in src/db/postgres_schema.sql.
CREATE TEMP TABLE cctp_relay_intents_v6 AS SELECT * FROM cctp_relay_intents;
DROP TABLE cctp_relay_intents;

CREATE TABLE cctp_parts_v7 (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  part_index INTEGER NOT NULL,
  amount TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('burning', 'burned', 'attested', 'minted', 'abandoned', 'landed')),
  burn_intent_id INTEGER NOT NULL REFERENCES sweep_intents (id),
  dest_head INTEGER NOT NULL,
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
  burn_tx_hash TEXT,
  burn_block_number INTEGER,
  burn_block_hash TEXT,
  burned_at INTEGER,
  message TEXT,
  message_hash TEXT,
  nonce TEXT,
  expiration_block INTEGER,
  attestation TEXT,
  reattestations INTEGER NOT NULL DEFAULT 0,
  mint_tx_hash TEXT,
  mint_block_number INTEGER,
  mint_block_hash TEXT,
  mint_log_index INTEGER,
  mint_amount TEXT,
  burn_message TEXT
);
INSERT INTO cctp_parts_v7
  (id, chain, deposit_key, part_index, amount, state, burn_intent_id, dest_head, token_messenger,
   message_transmitter, destination, destination_token, mint_recipient, source_domain,
   destination_domain, attestation_url, min_finality_threshold, max_fee, burn_tx_hash,
   burn_block_number, burn_block_hash, burned_at, message, message_hash, nonce, expiration_block,
   attestation, reattestations, mint_tx_hash, mint_block_number, mint_block_hash, mint_log_index,
   mint_amount)
SELECT
   id, chain, deposit_key, part_index, amount, state, burn_intent_id, dest_head, token_messenger,
   message_transmitter, destination, destination_token, mint_recipient, source_domain,
   destination_domain, attestation_url, min_finality_threshold, max_fee, burn_tx_hash,
   burn_block_number, burn_block_hash, burned_at, message, message_hash, nonce, expiration_block,
   attestation, reattestations, mint_tx_hash, mint_block_number, mint_block_hash, mint_log_index,
   mint_amount
FROM cctp_parts;
DROP TABLE cctp_parts;
ALTER TABLE cctp_parts_v7 RENAME TO cctp_parts;

CREATE UNIQUE INDEX uq_cctp_parts_burn_intent ON cctp_parts (burn_intent_id);
CREATE UNIQUE INDEX uq_cctp_parts_part ON cctp_parts (chain, deposit_key, part_index) WHERE state <> 'abandoned';
CREATE UNIQUE INDEX uq_cctp_parts_nonce ON cctp_parts (chain, nonce) WHERE nonce IS NOT NULL;
CREATE INDEX idx_cctp_parts_state ON cctp_parts (chain, state);
CREATE INDEX idx_cctp_parts_deposit ON cctp_parts (chain, deposit_key);

CREATE TRIGGER cctp_parts_fixed
BEFORE UPDATE OF chain, deposit_key, part_index, amount, burn_intent_id, dest_head, token_messenger,
  message_transmitter, destination, destination_token, mint_recipient, source_domain,
  destination_domain, attestation_url, min_finality_threshold, max_fee ON cctp_parts
BEGIN
  SELECT RAISE(ABORT, 'cctp_parts: a part''s identity and parameters never change');
END;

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
INSERT INTO cctp_relay_intents
  (id, chain, part_id, relayer, state, tx_hash, nonce, raw_tx, txs, passes, gone_block)
SELECT id, chain, part_id, relayer, state, tx_hash, nonce, raw_tx, txs, passes, gone_block
FROM cctp_relay_intents_v6;
DROP TABLE cctp_relay_intents_v6;
CREATE INDEX idx_cctp_relay_intents_part ON cctp_relay_intents (part_id);
CREATE INDEX idx_cctp_relay_intents_state ON cctp_relay_intents (chain, state);
CREATE UNIQUE INDEX uq_cctp_relay_intents_open ON cctp_relay_intents (chain) WHERE state = 'pending';

CREATE TRIGGER cctp_relay_intents_part_fixed
BEFORE UPDATE OF part_id, chain, relayer ON cctp_relay_intents
BEGIN
  SELECT RAISE(ABORT, 'cctp_relay_intents: an intent never changes its part');
END;
