-- Amendment 0010 A6: a held client's commanded sweep of one deposit. One
-- release per deposit, one per (client, operation_id); never changed.
CREATE TABLE releases (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  client TEXT NOT NULL,
  operation_id TEXT NOT NULL,
  chain TEXT NOT NULL,
  tx_hash TEXT NOT NULL,
  log_index INTEGER NOT NULL,
  registration_id TEXT NOT NULL,
  to_address TEXT NOT NULL,
  amount TEXT NOT NULL,
  requested_at INTEGER NOT NULL,
  UNIQUE (client, operation_id),
  UNIQUE (chain, tx_hash, log_index)
);
