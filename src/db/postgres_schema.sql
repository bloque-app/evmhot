-- Idempotent Postgres schema for evmhot, translated from
-- migrations/V1__initial.sql, V2__webhook_deliveries.sql, and
-- V3__next_index_counter.sql (SQLite). Matches PR #6's bootstrap style
-- (CREATE TABLE IF NOT EXISTS, run on every connect) to avoid adding a new
-- migration-framework dependency for a single-schema-version backend.
--
-- Notes on type choices vs. the SQLite schema:
--   * INTEGER counters that participate in derivation-index arithmetic
--     (derivation_index, log_index) use BIGINT rather than INTEGER:
--     derivation indices are 32-bit unsigned (SPEC REQ-KY-1) and can exceed
--     Postgres INTEGER's signed range (2147483647).
--   * decimals uses SMALLINT (u8 always fits).
--   * All amounts/hashes/ids stay TEXT, exactly like SQLite (arbitrary
--     precision amounts are handled as decimal strings by callers, not by
--     the database).

CREATE TABLE IF NOT EXISTS accounts (
  id TEXT PRIMARY KEY,
  derivation_index BIGINT NOT NULL,
  address TEXT NOT NULL UNIQUE,
  webhook_url TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS deposits (
  chain TEXT NOT NULL,
  tx_hash TEXT NOT NULL,
  account_id TEXT NOT NULL,
  amount TEXT NOT NULL,
  status TEXT NOT NULL,
  PRIMARY KEY (chain, tx_hash)
);
CREATE INDEX IF NOT EXISTS idx_deposits_chain_status ON deposits (chain, status);

CREATE TABLE IF NOT EXISTS erc20_deposits (
  chain TEXT NOT NULL,
  tx_hash TEXT NOT NULL,
  log_index BIGINT NOT NULL,
  account_id TEXT NOT NULL,
  amount TEXT NOT NULL,
  token_address TEXT NOT NULL,
  token_symbol TEXT NOT NULL,
  status TEXT NOT NULL,
  PRIMARY KEY (chain, tx_hash, log_index)
);
CREATE INDEX IF NOT EXISTS idx_erc20_deposits_chain_status ON erc20_deposits (chain, status);

CREATE TABLE IF NOT EXISTS token_metadata (
  chain TEXT NOT NULL,
  token_address TEXT NOT NULL,
  symbol TEXT NOT NULL,
  decimals SMALLINT NOT NULL,
  name TEXT NOT NULL,
  PRIMARY KEY (chain, token_address)
);

CREATE TABLE IF NOT EXISTS sweep_meta (
  chain TEXT NOT NULL,
  tx_hash TEXT NOT NULL,
  log_index BIGINT NOT NULL DEFAULT 0,
  sweep_tx_hash TEXT NOT NULL DEFAULT '',
  zero_balance_retry_count BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (chain, tx_hash, log_index)
);

CREATE TABLE IF NOT EXISTS sweep_failures (
  chain TEXT NOT NULL,
  tx_hash TEXT NOT NULL,
  log_index BIGINT NOT NULL DEFAULT 0,
  consecutive_failure_count BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (chain, tx_hash, log_index)
);

-- Holds the 'next_index' derivation counter (see register_account_auto) and
-- one 'last_block:<chain>' row per configured chain. Seeded to next_index=0
-- by `PostgresBackend::seed_next_index_if_missing` on first connect if the
-- bootstrap migration didn't already populate it.
CREATE TABLE IF NOT EXISTS state (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS webhook_deliveries (
  id TEXT NOT NULL,
  event TEXT NOT NULL,
  registration_id TEXT NOT NULL,
  webhook_url TEXT NOT NULL,
  payload TEXT NOT NULL,
  status TEXT NOT NULL,
  attempt_count BIGINT NOT NULL DEFAULT 0,
  last_http_status INTEGER,
  last_error TEXT,
  leased_until BIGINT,
  updated_at BIGINT NOT NULL,
  PRIMARY KEY (id, event)
);
CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_pending
  ON webhook_deliveries (status, attempt_count, updated_at);

-- F-002a (mirrors migrations/V4__sweep_coordinates_and_senders.sql). CREATE TABLE
-- IF NOT EXISTS never adds columns to a table that already exists, so the new
-- nullable columns are added explicitly.
ALTER TABLE deposits ADD COLUMN IF NOT EXISTS from_address TEXT;
ALTER TABLE erc20_deposits ADD COLUMN IF NOT EXISTS from_address TEXT;

CREATE TABLE IF NOT EXISTS sweeps (
  seq BIGSERIAL PRIMARY KEY,
  chain TEXT NOT NULL,
  tx_hash TEXT NOT NULL,
  log_index BIGINT NOT NULL DEFAULT 0,
  sweep_tx_hash TEXT NOT NULL,
  sweep_block_number BIGINT NOT NULL,
  sweep_block_hash TEXT NOT NULL,
  sweep_log_index BIGINT NOT NULL,
  sweep_amount TEXT NOT NULL,
  UNIQUE (chain, tx_hash, log_index, sweep_tx_hash, sweep_log_index)
);

-- F-002a review fixes (mirrors migrations/V5__sweep_intents_and_review.sql), plus a
-- sequence on erc20_deposits so detected deposits are read in insertion order.
ALTER TABLE sweeps ADD COLUMN IF NOT EXISTS sweep_target TEXT;
ALTER TABLE erc20_deposits ADD COLUMN IF NOT EXISTS review_kind TEXT;
ALTER TABLE deposits ADD COLUMN IF NOT EXISTS review_kind TEXT;
ALTER TABLE erc20_deposits ADD COLUMN IF NOT EXISTS seq BIGSERIAL;

CREATE TABLE IF NOT EXISTS sweep_intents (
  id BIGSERIAL PRIMARY KEY,
  chain TEXT NOT NULL,
  account_id TEXT NOT NULL,
  address TEXT NOT NULL,
  token_address TEXT NOT NULL,
  group_key TEXT NOT NULL,
  keys TEXT NOT NULL,
  part_index BIGINT NOT NULL,
  amount TEXT NOT NULL,
  target TEXT NOT NULL,
  state TEXT NOT NULL,
  tx_hash TEXT,
  nonce BIGINT,
  raw_tx TEXT,
  txs TEXT NOT NULL DEFAULT '[]',
  passes BIGINT NOT NULL DEFAULT 0,
  gone_block BIGINT NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_sweep_intents_state ON sweep_intents (chain, state);
CREATE UNIQUE INDEX IF NOT EXISTS uq_sweep_intents_open ON sweep_intents (chain, account_id) WHERE state = 'pending';

CREATE TABLE IF NOT EXISTS sweep_alerts (
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  kind TEXT NOT NULL,
  PRIMARY KEY (chain, deposit_key, kind)
);

-- F-005 (mirrors migrations/V6__cctp_burn.sql): the store for cctp_burn targets
-- (amendment 0008). New tables only.
CREATE TABLE IF NOT EXISTS deposit_routes (
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  token_address TEXT NOT NULL,
  route TEXT NOT NULL CHECK (route IN ('cctp_burn', 'others')),
  target_snapshot TEXT,
  PRIMARY KEY (chain, deposit_key),
  CHECK ((route = 'cctp_burn') = (target_snapshot IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS idx_deposit_routes_token ON deposit_routes (chain, token_address, route);

CREATE TABLE IF NOT EXISTS sender_verdicts (
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  verdict TEXT NOT NULL CHECK (verdict IN ('empty', 'delegation', 'contract')),
  PRIMARY KEY (chain, deposit_key)
);

CREATE TABLE IF NOT EXISTS cctp_parts (
  id BIGSERIAL PRIMARY KEY,
  chain TEXT NOT NULL,
  deposit_key TEXT NOT NULL,
  part_index BIGINT NOT NULL,
  amount TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('burning', 'burned', 'attested', 'minted', 'abandoned', 'landed')),
  burn_intent_id BIGINT NOT NULL REFERENCES sweep_intents (id),
  dest_head BIGINT NOT NULL,
  token_messenger TEXT NOT NULL,
  message_transmitter TEXT NOT NULL,
  destination TEXT NOT NULL,
  destination_token TEXT NOT NULL,
  mint_recipient TEXT NOT NULL,
  source_domain BIGINT NOT NULL,
  destination_domain BIGINT NOT NULL,
  attestation_url TEXT NOT NULL,
  min_finality_threshold BIGINT NOT NULL,
  max_fee TEXT NOT NULL,
  burn_tx_hash TEXT,
  burn_block_number BIGINT,
  burn_block_hash TEXT,
  burned_at BIGINT,
  message TEXT,
  message_hash TEXT,
  nonce TEXT,
  expiration_block BIGINT,
  attestation TEXT,
  reattestations BIGINT NOT NULL DEFAULT 0,
  mint_tx_hash TEXT,
  mint_block_number BIGINT,
  mint_block_hash TEXT,
  mint_log_index BIGINT,
  mint_amount TEXT,
  burn_message TEXT
);
-- V7 (F-005 T-005-04): the message an accepted burn's MessageSent carried, and a sixth
-- state, `landed` (a burn whose receipt is a success but fails the check: committed, never
-- abandoned automatically). A table made by V6 has the five-state CHECK under its default
-- name; it is widened once, and a later boot finds it widened and changes nothing.
ALTER TABLE cctp_parts ADD COLUMN IF NOT EXISTS burn_message TEXT;
DO $do$
BEGIN
  IF EXISTS (SELECT 1 FROM pg_constraint
             WHERE conrelid = 'cctp_parts'::regclass AND conname = 'cctp_parts_state_check'
               AND pg_get_constraintdef(oid) NOT LIKE '%landed%') THEN
    ALTER TABLE cctp_parts DROP CONSTRAINT cctp_parts_state_check;
    ALTER TABLE cctp_parts ADD CONSTRAINT cctp_parts_state_check
      CHECK (state IN ('burning', 'burned', 'attested', 'minted', 'abandoned', 'landed'));
  END IF;
END
$do$;
CREATE UNIQUE INDEX IF NOT EXISTS uq_cctp_parts_burn_intent ON cctp_parts (burn_intent_id);
CREATE UNIQUE INDEX IF NOT EXISTS uq_cctp_parts_part ON cctp_parts (chain, deposit_key, part_index) WHERE state <> 'abandoned';
CREATE UNIQUE INDEX IF NOT EXISTS uq_cctp_parts_nonce ON cctp_parts (chain, nonce) WHERE nonce IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_cctp_parts_state ON cctp_parts (chain, state);
CREATE INDEX IF NOT EXISTS idx_cctp_parts_deposit ON cctp_parts (chain, deposit_key);

-- A part's identity and parameters are set once. The function and its trigger are
-- created only when absent, so a normal boot writes nothing to the catalogs; the
-- whole schema also runs under the migration advisory lock (ensure_postgres_schema),
-- so two tasks booting together do not race.
DO $do$
BEGIN
  IF to_regproc('cctp_parts_fixed') IS NULL THEN
    CREATE FUNCTION cctp_parts_fixed() RETURNS trigger AS $$
    BEGIN
      IF NEW.chain IS DISTINCT FROM OLD.chain
         OR NEW.deposit_key IS DISTINCT FROM OLD.deposit_key
         OR NEW.part_index IS DISTINCT FROM OLD.part_index
         OR NEW.amount IS DISTINCT FROM OLD.amount
         OR NEW.burn_intent_id IS DISTINCT FROM OLD.burn_intent_id
         OR NEW.dest_head IS DISTINCT FROM OLD.dest_head
         OR NEW.token_messenger IS DISTINCT FROM OLD.token_messenger
         OR NEW.message_transmitter IS DISTINCT FROM OLD.message_transmitter
         OR NEW.destination IS DISTINCT FROM OLD.destination
         OR NEW.destination_token IS DISTINCT FROM OLD.destination_token
         OR NEW.mint_recipient IS DISTINCT FROM OLD.mint_recipient
         OR NEW.source_domain IS DISTINCT FROM OLD.source_domain
         OR NEW.destination_domain IS DISTINCT FROM OLD.destination_domain
         OR NEW.attestation_url IS DISTINCT FROM OLD.attestation_url
         OR NEW.min_finality_threshold IS DISTINCT FROM OLD.min_finality_threshold
         OR NEW.max_fee IS DISTINCT FROM OLD.max_fee THEN
        RAISE EXCEPTION 'cctp_parts: a part''s identity and parameters never change';
      END IF;
      RETURN NEW;
    END;
    $$ LANGUAGE plpgsql;
  END IF;
  IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname = 'cctp_parts_fixed' AND NOT tgisinternal) THEN
    CREATE TRIGGER cctp_parts_fixed BEFORE UPDATE ON cctp_parts
      FOR EACH ROW EXECUTE FUNCTION cctp_parts_fixed();
  END IF;
END
$do$;

CREATE TABLE IF NOT EXISTS cctp_relay_intents (
  id BIGSERIAL PRIMARY KEY,
  chain TEXT NOT NULL,
  part_id BIGINT NOT NULL REFERENCES cctp_parts (id),
  relayer TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN
    ('pending', 'succeeded', 'failed', 'dropped', 'review', 'review_gone', 'closed_by_operator')),
  tx_hash TEXT,
  nonce BIGINT,
  raw_tx TEXT,
  txs TEXT NOT NULL DEFAULT '[]',
  passes BIGINT NOT NULL DEFAULT 0,
  gone_block BIGINT NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_cctp_relay_intents_part ON cctp_relay_intents (part_id);
CREATE INDEX IF NOT EXISTS idx_cctp_relay_intents_state ON cctp_relay_intents (chain, state);
CREATE UNIQUE INDEX IF NOT EXISTS uq_cctp_relay_intents_open ON cctp_relay_intents (chain) WHERE state = 'pending';

DO $do$
BEGIN
  IF to_regproc('cctp_relay_intents_part_fixed') IS NULL THEN
    CREATE FUNCTION cctp_relay_intents_part_fixed() RETURNS trigger AS $$
    BEGIN
      IF NEW.part_id IS DISTINCT FROM OLD.part_id
         OR NEW.chain IS DISTINCT FROM OLD.chain
         OR NEW.relayer IS DISTINCT FROM OLD.relayer THEN
        RAISE EXCEPTION 'cctp_relay_intents: an intent never changes its part';
      END IF;
      RETURN NEW;
    END;
    $$ LANGUAGE plpgsql;
  END IF;
  IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname = 'cctp_relay_intents_part_fixed' AND NOT tgisinternal) THEN
    CREATE TRIGGER cctp_relay_intents_part_fixed BEFORE UPDATE ON cctp_relay_intents
      FOR EACH ROW EXECUTE FUNCTION cctp_relay_intents_part_fixed();
  END IF;
END
$do$;

-- Amendment 0010 A5 (mirrors migrations/V8__deposit_blocks.sql): the block of
-- each inbound token transfer, listed to a held client.
ALTER TABLE erc20_deposits ADD COLUMN IF NOT EXISTS block_number BIGINT;
ALTER TABLE erc20_deposits ADD COLUMN IF NOT EXISTS block_hash TEXT;
CREATE INDEX IF NOT EXISTS idx_erc20_deposits_account ON erc20_deposits (account_id);

-- Amendment 0010 A6 (mirrors migrations/V9__releases.sql): a held client's
-- commanded sweep of one deposit.
CREATE TABLE IF NOT EXISTS releases (
  seq BIGSERIAL PRIMARY KEY,
  client TEXT NOT NULL,
  operation_id TEXT NOT NULL,
  chain TEXT NOT NULL,
  tx_hash TEXT NOT NULL,
  log_index BIGINT NOT NULL,
  registration_id TEXT NOT NULL,
  to_address TEXT NOT NULL,
  amount TEXT NOT NULL,
  requested_at BIGINT NOT NULL,
  UNIQUE (client, operation_id),
  UNIQUE (chain, tx_hash, log_index)
);

