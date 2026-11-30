-- V5: AI reply drafts.
-- Rollback: migrations-down/V5__drafts.down.sql

-- One row per generated reply draft. `subject` and `body` are editable until the draft is saved
-- to the mailbox; the body starts as AI output and is untrusted text: it is displayed and
-- edited, never acted on. Nothing in Gleaner sends mail, a saved draft only sits in the
-- account's Drafts folder until the owner sends it from their own mail client.
-- Recipient and threading headers are derived from the original message when the draft is
-- saved, so they cannot drift from it.
CREATE TABLE mail_drafts (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id INTEGER NOT NULL REFERENCES mail_messages(id) ON DELETE CASCADE,
    subject    TEXT NOT NULL,
    body       TEXT NOT NULL,
    provider   TEXT NOT NULL,                            -- provider entry that wrote the draft
    model      TEXT,
    status     TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'saved')),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    saved_at   TEXT,                                     -- set when status = 'saved'
    CHECK (status <> 'saved' OR saved_at IS NOT NULL)
) STRICT;

CREATE INDEX idx_mail_drafts_message ON mail_drafts (message_id, id);
