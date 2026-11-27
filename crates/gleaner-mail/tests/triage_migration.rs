//! V4 migration: the up script creates the triage tables on top of V3 and the down script
//! removes them again without touching the mail itself.
//!
//! Runs the scripts on a raw connection so the test does not depend on which later migrations
//! exist.

use rusqlite::Connection;

const V3_UP: &str = include_str!("../../gleaner-core/migrations/V3__mail.sql");
const UP: &str = include_str!("../../gleaner-core/migrations/V4__triage.sql");
const DOWN: &str = include_str!("../../gleaner-core/migrations-down/V4__triage.down.sql");
const TABLES: [&str; 3] = ["mail_triage", "mail_ai_usage", "mail_digests"];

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
         INSERT INTO refinery_schema_history (version, name) VALUES (3, 'mail'), (4, 'triage');",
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

#[test]
fn up_script_creates_the_triage_tables() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    for table in TABLES {
        assert!(table_exists(&conn, table), "{table}");
    }
}

#[test]
fn triage_rows_are_constrained() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");

    // A finished row needs a category and a timestamp.
    assert!(
        conn.execute(
            "INSERT INTO mail_triage (message_id, status) VALUES (1, 'done')",
            []
        )
        .is_err()
    );
    // The category is an enum.
    assert!(
        conn.execute(
            "INSERT INTO mail_triage (message_id, status, category, triaged_at)
             VALUES (1, 'done', 'delete_everything', 'now')",
            []
        )
        .is_err()
    );
    conn.execute(
        "INSERT INTO mail_triage (message_id, status, category, triaged_at)
         VALUES (1, 'done', 'today', '2026-11-27T10:00:00Z')",
        [],
    )
    .expect("valid row");
    // One row per message.
    assert!(
        conn.execute(
            "INSERT INTO mail_triage (message_id, status) VALUES (1, 'failed')",
            []
        )
        .is_err()
    );
}

#[test]
fn deleting_a_message_deletes_its_triage_row() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    conn.execute(
        "INSERT INTO mail_triage (message_id, status, category, triaged_at)
         VALUES (1, 'done', 'info', '2026-11-27T10:00:00Z')",
        [],
    )
    .expect("row");

    conn.execute("DELETE FROM mail_messages WHERE id = 1", [])
        .expect("delete");

    let left: i64 = conn
        .query_row("SELECT COUNT(*) FROM mail_triage", [], |row| row.get(0))
        .expect("count");
    assert_eq!(left, 0);
}

#[test]
fn down_script_removes_the_tables_keeps_the_mail_and_clears_the_history_row() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    conn.execute(
        "INSERT INTO mail_triage (message_id, status, category, triaged_at)
         VALUES (1, 'done', 'info', '2026-11-27T10:00:00Z')",
        [],
    )
    .expect("row");

    conn.execute_batch(DOWN).expect("down");

    for table in TABLES {
        assert!(!table_exists(&conn, table), "{table}");
    }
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
        .expect("history");
    assert_eq!(max_version, 3);

    // And the up script can run again.
    conn.execute_batch(UP).expect("up again");
}
