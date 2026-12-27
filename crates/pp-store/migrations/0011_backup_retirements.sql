CREATE TABLE backup_retirements (
    id INTEGER PRIMARY KEY,
    runtime_account_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL,
    generation INTEGER NOT NULL CHECK (generation > 0),
    -- Explicit deletion uses the zero sentinel. Expiry is a Unix timestamp.
    expiry_ms INTEGER NOT NULL CHECK (expiry_ms >= 0),
    next_attempt_ms INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    UNIQUE (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
) STRICT;

CREATE INDEX backup_retirements_due
ON backup_retirements (runtime_account_id, next_attempt_ms, id);

-- Recover retirement events from records created before the outbox existed.
INSERT INTO backup_retirements (runtime_account_id, account_id, sandbox_id, generation, expiry_ms)
SELECT h.runtime_account_id, h.account_id, h.sandbox_id, json_extract(h.summary, '$.target.generation'),
       CASE WHEN json_extract(h.summary, '$.state') = 'deleted' THEN 0 ELSE h.expires_at_ms END
FROM hosted_sandboxes h
WHERE json_extract(h.summary, '$.state') = 'deleted'
   OR (json_extract(h.summary, '$.state') = 'expired' AND h.expires_at_ms > 0 AND EXISTS (
       SELECT 1 FROM hosted_attempts a WHERE a.runtime_account_id = h.runtime_account_id
       AND a.account_id = h.account_id AND a.host_id = h.host_id AND a.sandbox_id = h.sandbox_id
       AND a.disk_mib = 0));
