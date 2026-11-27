//! V3 migration: the up script creates the mail schema and the down script removes it again.
//!
//! Runs the scripts on a raw connection so the test does not depend on which later migrations
//! exist.

use rusqlite::Connection;

const UP: &str = include_str!("../../gleaner-core/migrations/V3__mail.sql");
const DOWN: &str = include_str!("../../gleaner-core/migrations-down/V3__mail.down.sql");
const TABLES: [&str; 4] = [
    "mail_accounts",
    "mail_folder_state",
    "mail_messages",
    "mail_policy_rules",
];

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .expect("query")
        == 1
}

fn history_conn() -> Connection {
    let conn = Connection::open_in_memory().expect("open");
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE refinery_schema_history (
             version INT4 PRIMARY KEY, name VARCHAR(255), applied_on VARCHAR(255),
             checksum VARCHAR(255));
         INSERT INTO refinery_schema_history (version, name) VALUES (3, 'mail');",
    )
    .expect("setup");
    conn
}

#[test]
fn up_script_creates_the_mail_tables() {
    let conn = history_conn();
    conn.execute_batch(UP).expect("up");
    for table in TABLES {
        assert!(table_exists(&conn, table), "{table}");
    }
}

#[test]
fn down_script_removes_them_and_the_history_row() {
    let conn = history_conn();
    conn.execute_batch(UP).expect("up");
    conn.execute(
        "INSERT INTO mail_accounts (name, email, host, port, security, auth_method, username, folders)
         VALUES ('a', 'a@b.c', 'localhost', 3143, 'plain', 'password', 'a', '[\"INBOX\"]')",
        [],
    )
    .expect("insert account");

    conn.execute_batch(DOWN).expect("down");

    for table in TABLES {
        assert!(!table_exists(&conn, table), "{table}");
    }
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM refinery_schema_history WHERE version = 3",
            [],
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(rows, 0);

    // The script is not needed twice, but a clean re-apply of the up script must work.
    conn.execute_batch(UP).expect("up again");
}

#[test]
fn schema_rejects_values_the_code_never_writes() {
    let conn = history_conn();
    conn.execute_batch(UP).expect("up");

    for bad in [
        // plain-text mail needs no extra column, but an unknown security mode is invalid
        "INSERT INTO mail_accounts (name, email, host, port, security, auth_method, username, folders)
         VALUES ('a', 'a@b.c', 'h', 1, 'ssl', 'password', 'u', '[]')",
        "INSERT INTO mail_accounts (name, email, host, port, security, auth_method, username, folders)
         VALUES ('b', 'a@b.c', 'h', 0, 'tls', 'password', 'u', '[]')",
        "INSERT INTO mail_accounts (name, email, host, port, security, auth_method, username, folders)
         VALUES ('c', 'a@b.c', 'h', 993, 'tls', 'basic', 'u', '[]')",
    ] {
        assert!(conn.execute(bad, []).is_err(), "{bad}");
    }
    // Messages cannot exist without their account.
    assert!(
        conn.execute(
            "INSERT INTO mail_messages (account_id, folder, uid, uid_validity, subject, from_addr, body_text)
             VALUES (999, 'INBOX', 1, 1, 's', 'a@b.c', 'b')",
            [],
        )
        .is_err()
    );
}
