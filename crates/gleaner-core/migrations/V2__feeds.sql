-- V2: RSS pipeline. Rollback: migrations-down/V2__feeds.down.sql

-- Subscribed feeds. `etag` and `last_modified` drive conditional GETs.
CREATE TABLE feeds (
    id                   INTEGER PRIMARY KEY,
    url                  TEXT    NOT NULL UNIQUE,
    title                TEXT,
    site_url             TEXT,
    etag                 TEXT,
    last_modified        TEXT,
    last_fetched_at      TEXT,
    last_error           TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    created_at           TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
) STRICT;

-- One row per entry. Text columns hold plain text only (HTML is flattened before storing).
-- Deduplication: the same GUID within a feed, or the same normalized URL anywhere.
CREATE TABLE feed_items (
    id            INTEGER PRIMARY KEY,
    feed_id       INTEGER NOT NULL REFERENCES feeds (id) ON DELETE CASCADE,
    guid          TEXT    NOT NULL,
    url           TEXT,
    url_key       TEXT,
    title         TEXT    NOT NULL,
    excerpt       TEXT    NOT NULL DEFAULT '',
    author        TEXT,
    published_at  TEXT,
    fetched_at    TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    score         INTEGER CHECK (score IS NULL OR score BETWEEN 0 AND 100),
    score_reason  TEXT,
    score_summary TEXT,
    scored_at     TEXT,
    score_attempts INTEGER NOT NULL DEFAULT 0,
    UNIQUE (feed_id, guid)
) STRICT;

CREATE UNIQUE INDEX feed_items_url_key ON feed_items (url_key) WHERE url_key IS NOT NULL;
CREATE INDEX feed_items_unscored ON feed_items (fetched_at) WHERE score IS NULL;
CREATE INDEX feed_items_score ON feed_items (score DESC) WHERE score IS NOT NULL;

-- Thumbs up (1) / thumbs down (-1). The title is kept so the signal survives when the
-- item or its feed is deleted (`item_id` then becomes NULL).
CREATE TABLE feed_feedback (
    id         INTEGER PRIMARY KEY,
    item_id    INTEGER REFERENCES feed_items (id) ON DELETE SET NULL,
    title      TEXT    NOT NULL,
    rating     INTEGER NOT NULL CHECK (rating IN (-1, 1)),
    created_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
) STRICT;

CREATE UNIQUE INDEX feed_feedback_item ON feed_feedback (item_id) WHERE item_id IS NOT NULL;
CREATE INDEX feed_feedback_recent ON feed_feedback (rating, id DESC);
