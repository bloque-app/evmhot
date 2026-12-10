-- Amendment 0010 A5: the block of each inbound token transfer, listed to a
-- held client. Nullable, so rows recorded before this migration stay valid.
ALTER TABLE erc20_deposits ADD COLUMN block_number INTEGER;
ALTER TABLE erc20_deposits ADD COLUMN block_hash TEXT;
CREATE INDEX idx_erc20_deposits_account ON erc20_deposits (account_id);
