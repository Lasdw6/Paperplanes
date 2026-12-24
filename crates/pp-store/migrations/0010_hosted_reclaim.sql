ALTER TABLE hosted_sandboxes ADD COLUMN finished_at_ms INTEGER;
ALTER TABLE hosted_sandboxes ADD COLUMN finished_state TEXT CHECK (finished_state IN ('expired', 'stopped'));
ALTER TABLE hosted_sandboxes ADD COLUMN reclaimed_at_ms INTEGER;
ALTER TABLE hosted_sandboxes ADD COLUMN stop_capture_id BLOB;
ALTER TABLE hosted_sandboxes ADD COLUMN stop_backup_owed INTEGER NOT NULL DEFAULT 0 CHECK (stop_backup_owed IN (0, 1));
ALTER TABLE hosted_mutations ADD COLUMN sandbox_id BLOB;

CREATE TABLE hosted_reclaims (
    sandbox_id BLOB PRIMARY KEY NOT NULL REFERENCES hosted_sandboxes(sandbox_id),
    create_id BLOB
) STRICT;

CREATE TRIGGER hosted_finish_time AFTER UPDATE OF dead ON sandboxes
WHEN OLD.dead = 0 AND NEW.dead = 1
BEGIN
    UPDATE hosted_sandboxes
    SET finished_state = CASE WHEN json_extract(summary, '$.state') = 'expired' THEN 'expired' ELSE 'stopped' END,
        finished_at_ms = CASE WHEN json_extract(summary, '$.state') = 'expired' THEN min(expires_at_ms, CAST(unixepoch('subsec') * 1000 AS INTEGER))
          ELSE CAST(unixepoch('subsec') * 1000 AS INTEGER) END
    WHERE runtime_account_id = NEW.account_id AND sandbox_id = NEW.id;
END;
