-- V1: core schema. Rollback: migrations-down/V1__core.down.sql

-- Small key/value store for user-editable state (for example the interest profile).
CREATE TABLE settings (
    key        TEXT NOT NULL PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
) STRICT;
