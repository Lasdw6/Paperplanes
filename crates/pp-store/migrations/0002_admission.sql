ALTER TABLE sandboxes ADD COLUMN ready INTEGER NOT NULL DEFAULT 1 CHECK (ready IN (0, 1));
CREATE INDEX sandboxes_capacity ON sandboxes (deleted, account_id, node_id, profile_id);
CREATE INDEX sandboxes_idempotency_expiry ON sandboxes (account_id, created_at_ms)
    WHERE idempotency_key IS NOT NULL;
