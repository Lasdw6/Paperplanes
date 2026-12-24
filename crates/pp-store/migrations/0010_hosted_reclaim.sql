ALTER TABLE hosted_sandboxes ADD COLUMN finished_at_ms INTEGER;
ALTER TABLE hosted_sandboxes ADD COLUMN stop_capture_id BLOB;
ALTER TABLE hosted_mutations ADD COLUMN sandbox_id BLOB;

CREATE TABLE hosted_reclaims (
    sandbox_id BLOB PRIMARY KEY NOT NULL REFERENCES hosted_sandboxes(sandbox_id),
    sequence INTEGER UNIQUE,
    deleted_at_ms INTEGER,
    CHECK ((sequence IS NULL) = (deleted_at_ms IS NULL))
) STRICT;

CREATE TRIGGER hosted_finish_time AFTER UPDATE OF dead ON sandboxes
WHEN OLD.dead = 0 AND NEW.dead = 1
BEGIN
    UPDATE hosted_sandboxes SET finished_at_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER)
    WHERE runtime_account_id = NEW.account_id AND sandbox_id = NEW.id;
END;
