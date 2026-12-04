CREATE TABLE hosted_enrollment (
    account_id TEXT PRIMARY KEY NOT NULL,
    host_id TEXT NOT NULL,
    origin TEXT NOT NULL,
    draining INTEGER NOT NULL DEFAULT 0 CHECK (draining IN (0, 1)),
    singleton INTEGER NOT NULL DEFAULT 1 UNIQUE CHECK (singleton = 1),
    UNIQUE (account_id, host_id)
) STRICT;

CREATE TABLE hosted_attempts (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    attempt_key TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    runtime_account_id TEXT NOT NULL,
    sandbox_id BLOB UNIQUE,
    disk_mib INTEGER NOT NULL CHECK (disk_mib >= 0),
    outcome TEXT NOT NULL,
    PRIMARY KEY (account_id, host_id, attempt_key),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_enrollment (account_id, host_id),
    FOREIGN KEY (runtime_account_id, sandbox_id) REFERENCES sandboxes (account_id, id)
) STRICT;

CREATE TABLE hosted_sandboxes (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL UNIQUE,
    runtime_account_id TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms >= 0),
    expiry_pending INTEGER NOT NULL DEFAULT 0 CHECK (expiry_pending IN (0, 1)),
    summary TEXT NOT NULL,
    grant TEXT,
    PRIMARY KEY (account_id, host_id, sandbox_id),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_enrollment (account_id, host_id),
    FOREIGN KEY (runtime_account_id, sandbox_id) REFERENCES sandboxes (account_id, id)
) STRICT;
CREATE INDEX hosted_expiry ON hosted_sandboxes (expires_at_ms)
    WHERE json_extract(summary, '$.state') = 'running' OR expiry_pending = 1;

CREATE TABLE hosted_mutations (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    purpose TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    mutation_id TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    outcome TEXT,
    PRIMARY KEY (account_id, host_id, purpose, resource_id, mutation_id),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_enrollment (account_id, host_id)
) STRICT;

CREATE TRIGGER hosted_sandbox_terminal AFTER UPDATE OF dead, deleted ON sandboxes
WHEN OLD.dead <> NEW.dead OR OLD.deleted <> NEW.deleted
BEGIN
    UPDATE hosted_sandboxes
    SET summary = json_set(summary,
        '$.state', CASE WHEN NEW.deleted = 1 THEN 'deleted' ELSE 'stopped' END,
        '$.revision', json_extract(summary, '$.revision') + 1),
        expiry_pending = 0
    WHERE runtime_account_id = NEW.account_id AND sandbox_id = NEW.id
      AND (NEW.deleted = 1 OR json_extract(summary, '$.state') = 'running');
END;
