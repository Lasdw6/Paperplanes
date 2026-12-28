-- Keep authorization and cancellation independently of the sandbox and
-- the latest attempt. An old order must stay fenced after disk cleanup.
CREATE TABLE hosted_placement_orders (
    runtime_account_id TEXT NOT NULL,
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL,
    generation INTEGER NOT NULL CHECK (generation >= 1),
    attempt_key TEXT,
    started_from TEXT,
    successor_host_id TEXT,
    retirement_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (retirement_confirmed IN (0, 1)),
    copy_deleted INTEGER NOT NULL DEFAULT 0 CHECK (copy_deleted IN (0, 1)),
    disposition TEXT NOT NULL CHECK (disposition IN ('placed', 'superseded', 'deleted')),
    PRIMARY KEY (runtime_account_id, sandbox_id, generation),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_enrollment(account_id, host_id)
) STRICT;

CREATE INDEX hosted_challenge_expiry ON hosted_challenges (expires_at);
