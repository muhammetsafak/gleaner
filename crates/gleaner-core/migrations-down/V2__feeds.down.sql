-- Rollback of V2__feeds.sql. Not applied automatically: run it by hand (or from a test)
-- against a database at version 2, then let the previous binary open it.
-- This deletes every subscribed feed, stored item and feedback record, and the interest profile.
DROP TABLE feed_feedback;
DROP TABLE feed_items;
DROP TABLE feeds;
DELETE FROM settings WHERE key LIKE 'feeds.%';
DELETE FROM refinery_schema_history WHERE version = 2;
