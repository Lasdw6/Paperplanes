ALTER TABLE sandboxes ADD COLUMN unpublished_since_ms INTEGER CHECK (unpublished_since_ms >= 0);
CREATE INDEX sandboxes_unpublished ON sandboxes (account_id, node_id, unpublished_since_ms)
    WHERE unpublished_since_ms IS NOT NULL AND deleted = 0 AND dead = 0;
