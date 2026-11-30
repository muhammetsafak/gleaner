-- Rollback of V3__mail.sql. Not applied automatically: run it by hand (or from a test)
-- against a database at version 3, then let the previous binary open it.
-- Synced mail and policy rules are lost; accounts must be added again.
DROP TABLE mail_policy_rules;
DROP TABLE mail_messages;
DROP TABLE mail_folder_state;
DROP TABLE mail_accounts;
DELETE FROM refinery_schema_history WHERE version = 3;
