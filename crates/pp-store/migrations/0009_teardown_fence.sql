CREATE TABLE admission_control (
    singleton INTEGER NOT NULL DEFAULT 1 UNIQUE CHECK (singleton = 1),
    teardown_fence_token BLOB,
    teardown_fence_operation_id TEXT,
    teardown_fence_expires_at_ms INTEGER,
    teardown_destroy_started INTEGER NOT NULL DEFAULT 0 CHECK (teardown_destroy_started IN (0, 1))
) STRICT;
INSERT INTO admission_control (singleton) VALUES (1);

CREATE TRIGGER sandbox_protect_during_teardown_fence
BEFORE UPDATE OF labels ON sandboxes
WHEN json_type(NEW.labels, '$."ppr.ignore"') IS NOT NULL
 AND json_type(OLD.labels, '$."ppr.ignore"') IS NULL
 AND EXISTS (
   SELECT 1 FROM admission_control
   WHERE teardown_fence_token IS NOT NULL
     AND (teardown_destroy_started = 1
          OR teardown_fence_expires_at_ms > CAST((unixepoch('subsec') * 1000) AS INTEGER))
 )
BEGIN
  SELECT RAISE(ABORT, 'teardown_fence');
END;