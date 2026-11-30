-- Rollback of V5__drafts.sql. Not applied automatically: run it by hand (or from a test)
-- against a database at version 5, then let the previous binary open it.
-- Stored drafts are lost; drafts already saved to a mailbox stay there, and mail is untouched.
DROP TABLE mail_drafts;
DELETE FROM refinery_schema_history WHERE version = 5;
