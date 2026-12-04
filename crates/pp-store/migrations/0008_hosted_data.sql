CREATE TABLE hosted_data_pins (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    last_proof_time INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, host_id),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_enrollment (account_id, host_id)
) STRICT;

CREATE TABLE hosted_signers (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    kid TEXT NOT NULL,
    jwk TEXT NOT NULL,
    active INTEGER NOT NULL CHECK (active IN (0, 1)),
    PRIMARY KEY (account_id, host_id, kid),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_data_pins (account_id, host_id)
) STRICT;

CREATE TABLE hosted_signer_set_receipts (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    version INTEGER NOT NULL,
    digest BLOB NOT NULL,
    applied_at TEXT NOT NULL,
    PRIMARY KEY (account_id, host_id, version),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_data_pins (account_id, host_id)
) STRICT;

CREATE TABLE hosted_proofs (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    jkt TEXT NOT NULL,
    jti TEXT NOT NULL,
    retain_through INTEGER NOT NULL,
    PRIMARY KEY (account_id, host_id, jkt, jti),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_data_pins (account_id, host_id)
) STRICT;
CREATE INDEX hosted_proof_expiry ON hosted_proofs (account_id, host_id, retain_through);

CREATE TABLE hosted_challenges (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    sandbox_id BLOB NOT NULL,
    generation INTEGER NOT NULL,
    grant_id TEXT NOT NULL,
    jkt TEXT NOT NULL,
    nonce TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, host_id, sandbox_id),
    FOREIGN KEY (account_id, host_id, sandbox_id) REFERENCES hosted_sandboxes (account_id, host_id, sandbox_id)
) STRICT;

CREATE TABLE hosted_revocations (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    PRIMARY KEY (account_id, host_id, kind, subject_id),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_data_pins (account_id, host_id)
) STRICT;

CREATE TABLE hosted_revocation_receipts (
    account_id TEXT NOT NULL,
    host_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    kind TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    applied_at TEXT NOT NULL,
    PRIMARY KEY (account_id, host_id, sequence),
    FOREIGN KEY (account_id, host_id) REFERENCES hosted_data_pins (account_id, host_id)
) STRICT;
