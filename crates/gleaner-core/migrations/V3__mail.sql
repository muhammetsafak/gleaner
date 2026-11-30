-- V3: mail accounts, synced messages and the AI provider policy (ADR-008).
-- Rollback: migrations-down/V3__mail.down.sql

-- Connection settings only. The password lives in the OS keyring, never here.
CREATE TABLE mail_accounts (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT NOT NULL UNIQUE,
    email        TEXT NOT NULL,
    host         TEXT NOT NULL,
    port         INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
    security     TEXT NOT NULL CHECK (security IN ('tls', 'starttls', 'plain')),
    auth_method  TEXT NOT NULL CHECK (auth_method IN ('password', 'xoauth2')),
    username     TEXT NOT NULL,
    folders      TEXT NOT NULL,                      -- JSON array of folder names to sync
    enabled      INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    last_sync_at TEXT,
    last_error   TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
) STRICT;

-- Where the previous sync of a folder stopped. A changed UIDVALIDITY invalidates last_uid.
CREATE TABLE mail_folder_state (
    account_id   INTEGER NOT NULL REFERENCES mail_accounts(id) ON DELETE CASCADE,
    folder       TEXT NOT NULL,
    uid_validity INTEGER NOT NULL,
    last_uid     INTEGER NOT NULL,
    updated_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    PRIMARY KEY (account_id, folder)
) STRICT;

CREATE TABLE mail_messages (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id     INTEGER NOT NULL REFERENCES mail_accounts(id) ON DELETE CASCADE,
    folder         TEXT NOT NULL,
    uid            INTEGER NOT NULL,
    uid_validity   INTEGER NOT NULL,
    message_id     TEXT,                              -- Message-ID header, no angle brackets
    in_reply_to    TEXT,
    refs           TEXT NOT NULL DEFAULT '[]',        -- JSON array, oldest first
    subject        TEXT NOT NULL,
    from_name      TEXT,
    from_addr      TEXT NOT NULL,                     -- lowercase, '' when unknown
    to_addrs       TEXT NOT NULL DEFAULT '[]',        -- JSON array
    cc_addrs       TEXT NOT NULL DEFAULT '[]',        -- JSON array
    sent_at        TEXT,                              -- Date header, UTC RFC 3339
    received_at    TEXT,                              -- INTERNALDATE, UTC RFC 3339
    body_text      TEXT NOT NULL,                     -- plain text, size-capped, untrusted
    body_truncated INTEGER NOT NULL DEFAULT 0 CHECK (body_truncated IN (0, 1)),
    size_bytes     INTEGER NOT NULL DEFAULT 0,
    is_seen        INTEGER NOT NULL DEFAULT 0 CHECK (is_seen IN (0, 1)),
    -- 1 = no allowed AI provider (ADR-008). Recomputed whenever the policy rules change.
    ai_blocked     INTEGER NOT NULL DEFAULT 1 CHECK (ai_blocked IN (0, 1)),
    fetched_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    UNIQUE (account_id, folder, uid_validity, uid)
) STRICT;

CREATE INDEX idx_mail_messages_message_id ON mail_messages (account_id, folder, message_id);
CREATE INDEX idx_mail_messages_received ON mail_messages (account_id, received_at);

-- Which AI providers may process mail. No rule for an account means no provider (default deny).
-- NULL patterns match everything. `providers` is a JSON array; an empty array is an explicit block.
CREATE TABLE mail_policy_rules (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    account_id     INTEGER NOT NULL REFERENCES mail_accounts(id) ON DELETE CASCADE,
    sender_pattern TEXT,
    folder_pattern TEXT,
    providers      TEXT NOT NULL DEFAULT '[]',
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
) STRICT;

-- One rule per (account, sender pattern, folder pattern); NULL is treated as '' because
-- SQLite considers NULLs distinct in plain UNIQUE constraints.
CREATE UNIQUE INDEX idx_mail_policy_rules_scope
    ON mail_policy_rules (account_id, COALESCE(sender_pattern, ''), COALESCE(folder_pattern, ''));
