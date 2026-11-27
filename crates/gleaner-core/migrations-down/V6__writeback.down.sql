-- Rollback of V6__writeback.sql. Not applied automatically: run it by hand (or from a test)
-- against a database at version 6, then let the previous binary open it.
-- Labels and keywords already written to the mailbox stay there; mail is untouched.
DROP TABLE mail_writeback;
DROP TABLE mail_writeback_accounts;
DELETE FROM refinery_schema_history WHERE version = 6;
