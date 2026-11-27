//! V6 migration: the up script adds the write-back tables on top of V3 and the down script
//! removes them again without touching the mail itself.
//!
//! Runs the scripts on a raw connection so the test does not depend on which later migrations
//! exist.

use rusqlite::Connection;

const V3_UP: &str = include_str!("../../gleaner-core/migrations/V3__mail.sql");
const UP: &str = include_str!("../../gleaner-core/migrations/V6__writeback.sql");
const DOWN: &str = include_str!("../../gleaner-core/migrations-down/V6__writeback.down.sql");

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0),
    )
    .expect("query")
        == 1
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .expect("count")
}

fn at_v3() -> Connection {
    let conn = Connection::open_in_memory().expect("open");
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE refinery_schema_history (
             version INT4 PRIMARY KEY, name VARCHAR(255), applied_on VARCHAR(255),
             checksum VARCHAR(255));
         INSERT INTO refinery_schema_history (version, name) VALUES (3, 'mail'), (6, 'writeback');",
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
fn writeback_up_script_creates_both_tables() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    assert!(table_exists(&conn, "mail_writeback"));
    assert!(table_exists(&conn, "mail_writeback_accounts"));
}

#[test]
fn writeback_rows_are_constrained_and_follow_their_owner() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");

    // Off unless switched on.
    conn.execute(
        "INSERT INTO mail_writeback_accounts (account_id) VALUES (1)",
        [],
    )
    .expect("account row");
    let enabled: i64 = conn
        .query_row("SELECT enabled FROM mail_writeback_accounts", [], |row| {
            row.get(0)
        })
        .expect("enabled");
    assert_eq!(enabled, 0);
    assert!(
        conn.execute(
            "INSERT INTO mail_writeback_accounts (account_id, enabled) VALUES (1, 2)",
            []
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO mail_writeback_accounts (account_id) VALUES (99)",
            []
        )
        .is_err(),
        "an unknown account"
    );

    conn.execute(
        "INSERT INTO mail_writeback (message_id, category, uid, uid_validity, applied_at)
         VALUES (1, 'urgent', 1, 1, '2026-11-27T10:00:00Z')",
        [],
    )
    .expect("mark");
    for bad in [
        "INSERT INTO mail_writeback (message_id, category, uid, uid_validity, applied_at)
         VALUES (1, 'urgent', 1, 1, 'x')", // one mark per message
        "INSERT INTO mail_writeback (message_id, category, uid, uid_validity, applied_at)
         VALUES (99, 'urgent', 1, 1, 'x')", // unknown message
    ] {
        assert!(conn.execute(bad, []).is_err(), "{bad}");
    }
    conn.execute("DELETE FROM mail_messages WHERE id = 1", [])
        .expect("delete message");
    assert_eq!(count(&conn, "mail_writeback"), 0);

    conn.execute("DELETE FROM mail_accounts WHERE id = 1", [])
        .expect("delete account");
    assert_eq!(count(&conn, "mail_writeback_accounts"), 0);
}

#[test]
fn writeback_status_defaults_to_applied_and_knows_only_two_states() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    conn.execute(
        "INSERT INTO mail_writeback (message_id, category, uid, uid_validity, applied_at)
         VALUES (1, 'urgent', 1, 1, 'x')",
        [],
    )
    .expect("mark");
    let status: String = conn
        .query_row("SELECT status FROM mail_writeback", [], |row| row.get(0))
        .expect("status");
    assert_eq!(status, "applied");
    conn.execute("UPDATE mail_writeback SET status = 'skipped'", [])
        .expect("skipped is a state");
    assert!(
        conn.execute("UPDATE mail_writeback SET status = 'done'", [])
            .is_err()
    );
}

#[test]
fn writeback_category_is_one_of_the_triage_categories() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    assert!(
        conn.execute(
            "INSERT INTO mail_writeback (message_id, category, uid, uid_validity, applied_at)
             VALUES (1, 'spam', 1, 1, 'x')",
            []
        )
        .is_err()
    );
}

#[test]
fn writeback_down_script_removes_the_tables_keeps_the_mail_and_clears_the_history_row() {
    let conn = at_v3();
    conn.execute_batch(UP).expect("up");
    conn.execute(
        "INSERT INTO mail_writeback (message_id, category, uid, uid_validity, applied_at)
         VALUES (1, 'info', 1, 1, 'x')",
        [],
    )
    .expect("mark");

    conn.execute_batch(DOWN).expect("down");

    assert!(!table_exists(&conn, "mail_writeback"));
    assert!(!table_exists(&conn, "mail_writeback_accounts"));
    assert_eq!(count(&conn, "mail_messages"), 1, "the mail is untouched");
    assert_eq!(count(&conn, "mail_accounts"), 1);
    let versions: Vec<i64> = conn
        .prepare("SELECT version FROM refinery_schema_history ORDER BY version")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(versions, vec![3]);

    // The up script can be applied again afterwards.
    conn.execute_batch(UP).expect("up again");
}
