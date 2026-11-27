-- Rollback of V4__triage.sql. Not applied automatically: run it by hand (or from a test)
-- against a database at version 4, then let the previous binary open it.
-- Triage results, the daily call counters and the digests are lost; mail itself is kept and
-- is triaged again when the newer binary returns.
DROP TABLE mail_digests;
DROP TABLE mail_ai_usage;
DROP TABLE mail_triage;
DELETE FROM refinery_schema_history WHERE version = 4;
