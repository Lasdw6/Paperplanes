ALTER TABLE sandboxes
    ADD COLUMN backup_paused_at_ms INTEGER CHECK (backup_paused_at_ms >= 0);
UPDATE sandboxes
    SET backup_paused_at_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER)
    WHERE state = 'paused' AND deleted = 0 AND dead = 0;
