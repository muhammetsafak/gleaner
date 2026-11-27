-- V4: mail triage results, the daily AI call counter and the daily digests.
-- Rollback: migrations-down/V4__triage.down.sql

-- One row per triaged message. No row means the message was not processed yet.
-- `failed` rows are retried until `attempts` reaches the limit kept in the application.
-- Every text column holds AI output and is untrusted: it is displayed, never acted on.
CREATE TABLE mail_triage (
    message_id      INTEGER PRIMARY KEY REFERENCES mail_messages(id) ON DELETE CASCADE,
    status          TEXT NOT NULL CHECK (status IN ('done', 'failed')),
    category        TEXT CHECK (category IN ('urgent', 'today', 'info', 'noise')),
    reason          TEXT NOT NULL DEFAULT '',
    summary         TEXT NOT NULL DEFAULT '',
    expected_action TEXT,                              -- what is expected of the owner, if anything
    deadline        TEXT,                              -- YYYY-MM-DD, if the mail names one
    provider        TEXT,                              -- provider entry that produced the answer
    model           TEXT,
    attempts        INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    last_error      TEXT,                              -- never contains mail content
    triaged_at      TEXT,                              -- UTC RFC 3339, set when status = 'done'
    updated_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    CHECK (status <> 'done' OR (category IS NOT NULL AND triaged_at IS NOT NULL))
) STRICT;

CREATE INDEX idx_mail_triage_status ON mail_triage (status, attempts);
CREATE INDEX idx_mail_triage_triaged_at ON mail_triage (triaged_at);

-- AI calls made per UTC day, for the daily cost ceiling (`mail.daily_call_limit`).
CREATE TABLE mail_ai_usage (
    day   TEXT PRIMARY KEY,                            -- YYYY-MM-DD, UTC
    calls INTEGER NOT NULL DEFAULT 0 CHECK (calls >= 0)
) STRICT;

-- Daily mail digest. One section per provider, because mail may only go to the providers its
-- policy allows (ADR-008), so a day's mail can be summarized by more than one provider.
CREATE TABLE mail_digests (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    day         TEXT NOT NULL,                         -- YYYY-MM-DD, UTC
    provider    TEXT NOT NULL,
    model       TEXT,
    overview    TEXT NOT NULL,                         -- AI output, untrusted
    message_ids TEXT NOT NULL DEFAULT '[]',            -- JSON array of the digested mail_messages ids
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    UNIQUE (day, provider)
) STRICT;
