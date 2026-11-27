-- V6: label write-back (ADR-005): per-account switch and what Gleaner already wrote.
-- Rollback: migrations-down/V6__writeback.down.sql

-- Write-back is off unless the owner turns it on; no row means off. Deleted with the account.
CREATE TABLE mail_writeback_accounts (
    account_id INTEGER PRIMARY KEY REFERENCES mail_accounts(id) ON DELETE CASCADE,
    enabled    INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
) STRICT;

-- The category whose label or keyword Gleaner last wrote onto a message, and where: the label
-- is only trusted while uid and uid_validity still match the message row. It lets a changed
-- classification remove exactly the old mark, and keeps unchanged mail from being written twice.
-- `skipped` rows say the server cannot take the mark (no labels, keywords not permitted in the
-- folder): nothing was written, and the message is not retried until its category changes or
-- the owner switches write-back off and on again. Without them every cycle would reconnect
-- just to be refused again. `category` is the classification the row is about;
-- `written_category` is what actually sits on the server (NULL: nothing was ever written), so
-- a skipped row never makes Gleaner forget a mark it still has to remove.
CREATE TABLE mail_writeback (
    message_id   INTEGER PRIMARY KEY REFERENCES mail_messages(id) ON DELETE CASCADE,
    status       TEXT NOT NULL DEFAULT 'applied' CHECK (status IN ('applied', 'skipped')),
    category     TEXT NOT NULL CHECK (category IN ('urgent', 'today', 'info', 'noise')),
    written_category TEXT CHECK (written_category IS NULL
                                 OR written_category IN ('urgent', 'today', 'info', 'noise')),
    uid          INTEGER NOT NULL,
    uid_validity INTEGER NOT NULL,
    applied_at   TEXT NOT NULL
) STRICT;
