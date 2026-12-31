-- Installed only when elastic retirement is switched on. The schema version
-- stays the same, so servers that never use it are unaffected.
CREATE TABLE elastic_admission (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    admission TEXT NOT NULL CHECK (admission IN ('verifying', 'open', 'closed', 'retiring')),
    epoch INTEGER NOT NULL DEFAULT 1 CHECK (epoch >= 1),
    opened INTEGER NOT NULL CHECK (opened IN (0, 1)),
    lease_deadline_ms INTEGER CHECK (lease_deadline_ms > 0),
    sequence INTEGER NOT NULL DEFAULT 0 CHECK (sequence >= 0),
    receipt TEXT,
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_enrollment (account_id, host_id)
) STRICT;

CREATE TABLE elastic_orders (
    operation_id TEXT PRIMARY KEY NOT NULL,
    fingerprint BLOB NOT NULL,
    outcome TEXT NOT NULL
) STRICT;

-- These hold even if an older runtime opens this database or the switch is
-- turned off, because neither knows to check the tables above.
CREATE TRIGGER elastic_refuse_sandbox BEFORE INSERT ON sandboxes
WHEN EXISTS (SELECT 1 FROM elastic_admission WHERE admission IN ('closed', 'retiring'))
BEGIN
    SELECT RAISE(ABORT, 'elastic_closed');
END;

CREATE TRIGGER elastic_refuse_hosted BEFORE INSERT ON hosted_attempts
WHEN NEW.sandbox_id IS NOT NULL
    AND EXISTS (SELECT 1 FROM elastic_admission WHERE admission <> 'open')
BEGIN
    SELECT RAISE(ABORT, 'elastic_closed');
END;

CREATE TRIGGER elastic_limit_lease BEFORE INSERT ON hosted_sandboxes
WHEN EXISTS (SELECT 1 FROM elastic_admission WHERE NEW.expires_at_ms > lease_deadline_ms)
BEGIN
    SELECT RAISE(ABORT, 'elastic_lease_deadline');
END;

-- A later end has to be one that was granted above, before or after the
-- deadline moved. Other changes to an existing record always pass.
CREATE TRIGGER elastic_limit_update BEFORE UPDATE OF expires_at_ms ON hosted_sandboxes
WHEN NEW.expires_at_ms > OLD.expires_at_ms
    AND EXISTS (SELECT 1 FROM elastic_admission WHERE NEW.expires_at_ms > lease_deadline_ms)
    AND NOT EXISTS (
        SELECT 1 FROM hosted_lease_changes c
        WHERE c.runtime_account_id = NEW.runtime_account_id AND c.sandbox_id = NEW.sandbox_id
            AND json_extract(c.change, '$.expires_at_ms') >= NEW.expires_at_ms
    )
BEGIN
    SELECT RAISE(ABORT, 'elastic_lease_deadline');
END;

CREATE TRIGGER elastic_limit_extension BEFORE INSERT ON hosted_lease_changes
WHEN EXISTS (
    SELECT 1 FROM elastic_admission
    WHERE json_extract(NEW.change, '$.expires_at_ms') > lease_deadline_ms
)
BEGIN
    SELECT RAISE(ABORT, 'elastic_lease_deadline');
END;
