-- Rollback of V1__core.sql. Not applied automatically: run it by hand (or from a test)
-- against a database at version 1, then let the previous binary open it.
DROP TABLE settings;
DELETE FROM refinery_schema_history WHERE version = 1;
