//! What `ImapSource` really puts on the wire when it writes marks, against a tiny scripted
//! IMAP server (no Docker needed). Gmail itself cannot be tested here, so this pins the exact
//! command lines: `SELECT` (not `EXAMINE`), `X-GM-LABELS` for Gmail, `FLAGS.SILENT` keywords
//! elsewhere, and the refusal to write keywords a folder does not allow.

use std::sync::{Arc, Mutex};

use gleaner_mail::{
    AccountConfig, AuthMethod, Credentials, Error, ImapSource, MailSource, Security,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// How the scripted server answers.
#[derive(Clone, Copy)]
struct Script {
    gmail: bool,
    /// `PERMANENTFLAGS` line of the `SELECT` answer.
    permanent: &'static str,
    uid_validity: u32,
}

/// Serves one connection; returns the port and the command lines received (tags removed).
async fn serve(script: Script) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&commands);
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let (reader, mut writer) = socket.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer
            .write_all(b"* OK IMAP4rev1 ready\r\n")
            .await
            .expect("greeting");
        while let Ok(Some(line)) = lines.next_line().await {
            let (tag, command) = line.split_once(' ').unwrap_or((&line, ""));
            seen.lock().unwrap().push(command.to_owned());
            let upper = command.to_ascii_uppercase();
            let reply = if upper.starts_with("CAPABILITY") {
                let extra = if script.gmail { " X-GM-EXT-1" } else { "" };
                format!("* CAPABILITY IMAP4rev1{extra}\r\n{tag} OK done\r\n")
            } else if upper.starts_with("SELECT") || upper.starts_with("EXAMINE") {
                format!(
                    "* 3 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {}] ok\r\n\
                     * OK [UIDNEXT 9] ok\r\n\
                     * FLAGS (\\Answered \\Seen)\r\n\
                     * OK [PERMANENTFLAGS ({})] ok\r\n\
                     {tag} OK [READ-WRITE] done\r\n",
                    script.uid_validity, script.permanent
                )
            } else if upper.starts_with("UID STORE") && upper.contains("X-GM-LABELS") {
                // Gmail echoes the message's labels as an untagged FETCH.
                format!(
                    "* 1 FETCH (UID 5 X-GM-LABELS (\\Inbox \"Gleaner/Urgent\"))\r\n{tag} OK done\r\n"
                )
            } else if upper.starts_with("UID STORE") {
                format!("{tag} OK done\r\n")
            } else if upper.starts_with("LOGOUT") {
                format!("* BYE bye\r\n{tag} OK done\r\n")
            } else {
                // LOGIN and anything else.
                format!("{tag} OK done\r\n")
            };
            writer.write_all(reply.as_bytes()).await.expect("reply");
            if upper.starts_with("LOGOUT") {
                break;
            }
        }
    });
    (port, commands)
}

async fn connect(script: Script) -> (ImapSource, Arc<Mutex<Vec<String>>>) {
    let (port, commands) = serve(script).await;
    let config = AccountConfig {
        name: "wire".to_owned(),
        email: "me@localhost".to_owned(),
        host: "127.0.0.1".to_owned(),
        port,
        security: Security::Plain,
        auth: AuthMethod::Password,
        username: "me".to_owned(),
        folders: vec!["INBOX".to_owned()],
    };
    let source = ImapSource::connect(&config, &Credentials::Password("pw".to_owned()))
        .await
        .expect("connect");
    (source, commands)
}

/// The commands seen so far, minus connection set-up.
fn writes(commands: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| {
            let c = c.to_ascii_uppercase();
            c.starts_with("SELECT") || c.starts_with("EXAMINE") || c.starts_with("UID STORE")
        })
        .cloned()
        .collect()
}

const GMAIL: Script = Script {
    gmail: true,
    permanent: "\\Seen \\*",
    uid_validity: 7,
};

#[tokio::test]
async fn writeback_wire_gmail_labels_use_x_gm_labels_after_a_select() {
    let (mut source, commands) = connect(GMAIL).await;
    assert!(source.capabilities().labels);

    let folder = source.open_for_write("INBOX").await.expect("open");
    assert_eq!(folder.uid_validity, 7);
    source
        .set_label("INBOX", 5, "Gleaner/Urgent")
        .await
        .expect("add");
    source
        .remove_label("INBOX", 5, "Gleaner/Noise")
        .await
        .expect("remove");

    assert_eq!(
        writes(&commands),
        vec![
            "SELECT \"INBOX\"".to_owned(),
            "UID STORE 5 +X-GM-LABELS (\"Gleaner/Urgent\")".to_owned(),
            "UID STORE 5 -X-GM-LABELS (\"Gleaner/Noise\")".to_owned(),
        ],
        "one SELECT serves every write to the same folder"
    );
    source.close().await;
}

#[tokio::test]
async fn writeback_wire_keywords_use_flags_where_the_server_allows_them() {
    let (mut source, commands) = connect(Script {
        gmail: false,
        ..GMAIL
    })
    .await;
    let capabilities = source.capabilities();
    assert!(!capabilities.labels && capabilities.flags);

    let folder = source.open_for_write("INBOX").await.expect("open");
    assert!(folder.keywords, "\\* allows new keywords");
    source
        .set_flag("INBOX", 5, "Gleaner-Urgent", true)
        .await
        .expect("set");
    source
        .set_flag("INBOX", 5, "Gleaner-Noise", false)
        .await
        .expect("clear");
    // Labels are a Gmail feature.
    assert!(matches!(
        source.set_label("INBOX", 5, "Gleaner/Urgent").await,
        Err(Error::Unsupported(_))
    ));

    assert_eq!(
        writes(&commands),
        vec![
            "SELECT \"INBOX\"".to_owned(),
            "UID STORE 5 +FLAGS.SILENT (Gleaner-Urgent)".to_owned(),
            "UID STORE 5 -FLAGS.SILENT (Gleaner-Noise)".to_owned(),
        ]
    );
    source.close().await;
}

#[tokio::test]
async fn writeback_wire_keywords_are_refused_where_permanentflags_forbid_them() {
    let (mut source, commands) = connect(Script {
        gmail: false,
        permanent: "\\Seen \\Answered",
        uid_validity: 7,
    })
    .await;

    let folder = source.open_for_write("INBOX").await.expect("open");
    assert!(!folder.keywords);
    let refused = source.set_flag("INBOX", 5, "Gleaner-Urgent", true).await;

    assert!(matches!(refused, Err(Error::Unsupported(_))), "{refused:?}");
    assert_eq!(
        writes(&commands),
        vec!["SELECT \"INBOX\"".to_owned()],
        "no STORE was sent"
    );
    // A system flag is not a keyword and needs no permission.
    source
        .set_flag("INBOX", 5, "\\Seen", true)
        .await
        .expect("system flag");
    assert_eq!(
        writes(&commands).last().map(String::as_str),
        Some("UID STORE 5 +FLAGS.SILENT (\\Seen)")
    );
    source.close().await;
}

#[tokio::test]
async fn writeback_wire_keywords_listed_by_name_are_allowed_without_the_wildcard() {
    let (mut source, _commands) = connect(Script {
        gmail: false,
        permanent: "\\Seen Gleaner-Urgent Gleaner-Today Gleaner-Info Gleaner-Noise",
        uid_validity: 7,
    })
    .await;

    let folder = source.open_for_write("INBOX").await.expect("open");

    assert!(folder.keywords);
    source.close().await;
}

#[tokio::test]
async fn writeback_wire_a_flag_cannot_smuggle_a_second_command() {
    let (mut source, commands) = connect(GMAIL).await;

    for flag in ["a) \\Deleted (b", "x\r\nA1 LOGOUT", "", "a b"] {
        let refused = source.set_flag("INBOX", 5, flag, true).await;
        assert!(refused.is_err(), "{flag:?}");
    }
    let refused = source.set_label("INBOX", 5, "x\r\nA1 LOGOUT").await;
    assert!(refused.is_err());

    assert!(
        writes(&commands)
            .iter()
            .all(|c| !c.to_ascii_uppercase().starts_with("UID STORE")),
        "{:?}",
        writes(&commands)
    );
    source.close().await;
}

#[tokio::test]
async fn writeback_wire_reading_a_folder_still_uses_examine() {
    let (mut source, commands) = connect(GMAIL).await;

    // `fetch_new` on an empty-looking folder: EXAMINE, never SELECT.
    let _ = source
        .fetch_new("INBOX", None, &gleaner_mail::FetchLimits::default())
        .await;

    let seen = writes(&commands);
    assert_eq!(seen.first().map(String::as_str), Some("EXAMINE \"INBOX\""));
    assert!(seen.iter().all(|c| !c.starts_with("SELECT")), "{seen:?}");
    source.close().await;
}
