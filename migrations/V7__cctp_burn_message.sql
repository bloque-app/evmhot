-- F-005 T-005-04 (amendment 0008 A2, REQ-SW-16): an accepted burn keeps the message its
-- MessageSent log carried, as the source network emitted it. Nullable: parts written
-- before this migration have none, and a part has one only once its burn is accepted.
-- Mirrored for Postgres in src/db/postgres_schema.sql.
ALTER TABLE cctp_parts ADD COLUMN burn_message TEXT;
