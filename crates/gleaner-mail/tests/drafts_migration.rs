//! V5 migration: the up script creates the drafts table on top of V3 and the down script
//! removes it again without touching the mail itself.
//!
//! Runs the scripts on a raw connection so the test does not depend on which later migrations
//! exist.

use rusqlite::Connection;

const V3_UP: &str = include_str!("../../gleaner-core/migrations/V3__mail.sql");
const UP: &str = include_str!("../../gleaner-core/migrations/V5__drafts.sql");
const DOWN: &str = include_str!("../../gleaner-core/migrations-down/V5__drafts.down.sql");

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .expect("query")
        == 1
}

fn at_v3() -> Connection {
    let conn = Connection::open_in_memory().expect("open");
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE refinery_schema_history (
             version INT4 PRIMARY KEY, name VARCHAR(255), applied_on VARCHAR(255),
             checksum VARCHAR(255));
         INSERT INTO refinery_schema_history (version, name) VALUES (3, 'mail'), (5, 'drafts');",
    )
    .expect("setup");
    conn.execute_batch(V3_UP).expect("v3");
    conn.execute(
        "INSERT INTO mail_accounts (name, email, host, port, security, auth_method, username, folders)
         VALUES ('a', 'a@b.c', 'localhost', 3143, 'plain', 'password', 'a', '[\"INBOX\"]')",
        [],
    )
    .expect("account");
    conn.execute(
        "INSERT INTO mail_messages (account_id, folder, uid, uid_validity, subject, from_addr, body_text)
         VALUES (1, 'INBOX', 1, 1, 's', 'x@y.z', 'b')",
        [],
    )
    .expect("message");
    conn
}

fn draft_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM mail_drafts", [], |row| row.get(0))
        .expect("count")
}

#[test]
fn up_script_creates_the_drafts_table() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    assert!(table_exists(&conn, "mail_drafts"));
}

#[test]
fn draft_rows_are_constrained() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");

    conn.execute(
        "INSERT INTO mail_drafts (message_id, subject, body, provider) VALUES (1, 'Re: s', 'b', 'fake')",
        [],
    )
    .expect("valid row: status defaults to 'draft'");
    let status: String = conn
        .query_row("SELECT status FROM mail_drafts", [], |row| row.get(0))
        .expect("status");
    assert_eq!(status, "draft");

    // The status is an enum.
    assert!(
        conn.execute(
            "INSERT INTO mail_drafts (message_id, subject, body, provider, status)
             VALUES (1, 's', 'b', 'fake', 'sent')",
            []
        )
        .is_err(),
        "there is no 'sent' state"
    );
    // A saved draft says when.
    assert!(
        conn.execute(
            "INSERT INTO mail_drafts (message_id, subject, body, provider, status)
             VALUES (1, 's', 'b', 'fake', 'saved')",
            []
        )
        .is_err()
    );
    // It must belong to a message.
    assert!(
        conn.execute(
            "INSERT INTO mail_drafts (message_id, subject, body, provider) VALUES (99, 's', 'b', 'fake')",
            []
        )
        .is_err()
    );
    // Several drafts per message are fine (regenerating).
    conn.execute(
        "INSERT INTO mail_drafts (message_id, subject, body, provider) VALUES (1, 's', 'b2', 'fake')",
        [],
    )
    .expect("second draft");
    assert_eq!(draft_count(&conn), 2);
}

#[test]
fn deleting_a_message_deletes_its_drafts() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    conn.execute(
        "INSERT INTO mail_drafts (message_id, subject, body, provider) VALUES (1, 's', 'b', 'fake')",
        [],
    )
    .expect("draft");

    conn.execute("DELETE FROM mail_messages WHERE id = 1", [])
        .expect("delete");

    assert_eq!(draft_count(&conn), 0);
}

#[test]
fn down_script_removes_the_table_keeps_the_mail_and_clears_the_history_row() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    conn.execute(
        "INSERT INTO mail_drafts (message_id, subject, body, provider) VALUES (1, 's', 'b', 'fake')",
        [],
    )
    .expect("draft");

    conn.execute_batch(DOWN).expect("down");

    assert!(!table_exists(&conn, "mail_drafts"));
    let messages: i64 = conn
        .query_row("SELECT COUNT(*) FROM mail_messages", [], |row| row.get(0))
        .expect("count");
    assert_eq!(messages, 1);
    let max_version: i64 = conn
        .query_row(
            "SELECT MAX(version) FROM refinery_schema_history",
            [],
            |row| row.get(0),
        )
        .expect("version");
    assert_eq!(max_version, 3, "the history row of V5 is gone");

    // The up script applies again after a rollback.
    conn.execute_batch(UP).expect("up again");
    assert!(table_exists(&conn, "mail_drafts"));
}
