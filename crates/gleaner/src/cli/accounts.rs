//! `gleaner accounts ...`.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write};

use anyhow::{Context, bail};
use clap::{Args, Subcommand, ValueEnum};
use gleaner_core::{AppPaths, Config, Database, Secrets};
use gleaner_mail::account::{add_account, load_credentials, remove_account};
use gleaner_mail::sync::sync_imap_account;
use gleaner_mail::{
    Account, AccountConfig, AuthMethod, FetchLimits, ImapSource, MailSource, MailStore, NewRule,
    PolicyRule, PolicyStore, Security, WritebackStore,
};

#[derive(Debug, Args)]
pub struct AccountsArgs {
    #[command(subcommand)]
    pub command: AccountsCommand,
}

#[derive(Debug, Subcommand)]
pub enum AccountsCommand {
    /// Add a mail account interactively (the password goes to the OS keyring).
    ///
    /// Anything not given as an option is asked for.
    Add(AddArgs),
    /// List configured accounts.
    List,
    /// Remove an account and everything Gleaner stored for it.
    ///
    /// Deletes the account, its messages, triage results, drafts, label write-back records and
    /// rules from the local database, and its password and OAuth token from the OS keyring.
    ///
    /// Daily digests that include any of its mail are deleted too. A digest is shared by all
    /// accounts, so other accounts' mail of those days loses its summary as well. Today's
    /// digest is rebuilt from the remaining accounts only once new mail of theirs is triaged
    /// (a running `gleaner serve` is not told about the removal); summaries of earlier days
    /// are gone for good.
    ///
    /// The mailbox itself is not touched: labels and keywords Gleaner wrote earlier and drafts
    /// it saved stay on the server.
    Remove {
        /// Account ID as shown by `accounts list`.
        id: i64,
        /// Do not ask for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Test the connection of an account.
    Test {
        /// Account ID as shown by `accounts list`.
        id: i64,
    },
    /// Fetch new mail for an account now.
    Sync {
        /// Account ID as shown by `accounts list`.
        id: i64,
    },
    /// Allow an AI provider to process mail of an account.
    Allow {
        /// Account ID as shown by `accounts list`.
        id: i64,
        /// Provider name from the `[ai.providers]` config section.
        provider: String,
    },
    /// Turn writing triage labels back into the mailbox on or off for an account.
    ///
    /// On Gmail the category becomes a `Gleaner/<Category>` label; on other IMAP servers it
    /// becomes a `Gleaner-<Category>` keyword where the server allows keywords. Off by default.
    /// Turning it off leaves marks that are already there untouched. Mail that no AI provider
    /// may process (see `accounts allow`) never gets a mark, and a mark it already carries is
    /// removed.
    Writeback {
        /// Account ID as shown by `accounts list`.
        id: i64,
        /// `on` or `off`.
        #[arg(value_enum)]
        state: Switch,
    },
}

/// The argument of `accounts writeback`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

/// Answers for `accounts add`; every missing one is prompted for.
#[derive(Debug, Args, Default)]
pub struct AddArgs {
    /// Short display name of the account.
    #[arg(long)]
    pub name: Option<String>,
    /// The mailbox address.
    #[arg(long)]
    pub email: Option<String>,
    /// IMAP server host name.
    #[arg(long)]
    pub host: Option<String>,
    /// IMAP port (default depends on the security mode).
    #[arg(long)]
    pub port: Option<u16>,
    /// Connection security: `tls`, `starttls` or `plain` (`plain` only for localhost).
    #[arg(long)]
    pub security: Option<String>,
    /// Login name (default: the address).
    #[arg(long)]
    pub username: Option<String>,
    /// Comma-separated folders to sync (default: INBOX).
    #[arg(long)]
    pub folders: Option<String>,
    /// Read the password from the first line of stdin instead of prompting.
    #[arg(long)]
    pub password_stdin: bool,
}

pub async fn run(paths: &AppPaths, args: AccountsArgs) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let config = Config::load(&paths.config_file())?;
    let database = Database::open(&paths.database_file())?;
    let store = MailStore::new(database.clone());
    let policy = PolicyStore::new(database);
    let writeback = WritebackStore::new(&store);

    match args.command {
        AccountsCommand::Add(add) => {
            let input = collect_add_input(add)?;
            let secrets = Secrets::keyring();
            let account = add_account(&store, &secrets, input.config, &input.password)?;
            println!(
                "added account {} ({}). No AI provider is allowed for it yet; \
                 use `gleaner accounts allow {} <provider>`.",
                account.id, account.config.name, account.id
            );
            Ok(())
        }
        AccountsCommand::List => {
            let accounts = store.list_accounts()?;
            let rules = policy.list_rules(None)?;
            let mut writeback_on = Vec::new();
            for account in &accounts {
                if writeback.is_enabled(account.id)? {
                    writeback_on.push(account.id);
                }
            }
            print!("{}", render_account_list(&accounts, &rules, &writeback_on));
            Ok(())
        }
        AccountsCommand::Remove { id, yes } => {
            let account = require_account(&store, id)?;
            if !yes && !confirm_removal(&account, std::io::stdin().is_terminal())? {
                println!("account {id} was not removed");
                return Ok(());
            }
            println!(
                "{}",
                remove_with_secrets(&store, &Secrets::keyring(), &account)?
            );
            Ok(())
        }
        AccountsCommand::Test { id } => {
            let account = require_account(&store, id)?;
            println!("{}", test_connection(&account, &Secrets::keyring()).await?);
            Ok(())
        }
        AccountsCommand::Sync { id } => {
            let account = require_account(&store, id)?;
            let limits = FetchLimits::with_max_body_bytes(config.mail.max_body_bytes);
            let report = sync_imap_account(&store, &Secrets::keyring(), &account, &limits).await?;
            println!(
                "account {id}: {} new message(s), {} of them not sent to AI (no allowing rule), \
                 {} already known",
                report.inserted(),
                report.blocked(),
                report.skipped()
            );
            let errors = report.errors();
            if !errors.is_empty() {
                bail!("some folders failed: {}", errors.join("; "));
            }
            Ok(())
        }
        AccountsCommand::Allow { id, provider } => {
            require_account(&store, id)?;
            let known: Vec<&str> = config.ai.providers.keys().map(String::as_str).collect();
            let rule = allow_provider(&policy, id, &provider, &known)?;
            println!(
                "account {id}: mail may now be processed by: {}",
                rule.providers.join(", ")
            );
            Ok(())
        }
        AccountsCommand::Writeback { id, state } => {
            require_account(&store, id)?;
            println!("{}", set_writeback(&writeback, id, state)?);
            Ok(())
        }
    }
}

/// Switches label write-back for the account and describes the result.
fn set_writeback(store: &WritebackStore, id: i64, state: Switch) -> anyhow::Result<String> {
    let on = state == Switch::On;
    store.set_enabled(id, on)?;
    Ok(if on {
        format!(
            "account {id}: triage labels will be written to the mailbox after each cycle \
             (a Gmail label, or an IMAP keyword where the server allows it)"
        )
    } else {
        format!("account {id}: no more labels will be written; marks already in the mailbox stay")
    })
}

/// Deletes the account with all its local data, the daily digests that include its mail and
/// its keyring entries; returns the report. A missing keyring entry is not an error. A failing
/// keyring leaves the account in place, so the command can be run again.
fn remove_with_secrets(
    store: &MailStore,
    secrets: &Secrets,
    account: &Account,
) -> anyhow::Result<String> {
    let messages = store.count_messages(account.id)?;
    let digests = remove_account(store, secrets, account.id).with_context(|| {
        format!(
            "account {} was not removed; fix the problem and run the command again",
            account.id
        )
    })?;
    Ok(format!(
        "removed account {} ({}) with {messages} stored message(s), {digests} daily digest(s) \
         and its saved credentials. Labels, keywords and drafts Gleaner already put into the \
         mailbox are still there.",
        account.id, account.config.name
    ))
}

/// Asks on the terminal whether to remove `account`. Only `y` / `yes` confirms. Without a
/// terminal nothing can be asked, so it is refused and `--yes` is named.
fn confirm_removal(account: &Account, interactive: bool) -> anyhow::Result<bool> {
    if !interactive {
        bail!(
            "not removing account {} without confirmation; pass --yes",
            account.id
        );
    }
    eprint!(
        "Remove account {} ({}, {}) and all mail data stored for it, including the daily \
         digests that cover its mail? The mailbox itself is not touched. [y/N]: ",
        account.id, account.config.name, account.config.email
    );
    std::io::stderr().flush().ok();
    Ok(is_yes(&read_line()?))
}

fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn require_account(store: &MailStore, id: i64) -> anyhow::Result<Account> {
    store
        .get_account(id)?
        .with_context(|| format!("no account with id {id}; see `gleaner accounts list`"))
}

/// Adds `provider` to the account-wide rule of `account_id` (creating it if needed).
///
/// `configured` are the provider names from the config; naming any other provider is an error
/// so a typo cannot silently leave the account blocked.
pub fn allow_provider(
    policy: &PolicyStore,
    account_id: i64,
    provider: &str,
    configured: &[&str],
) -> anyhow::Result<PolicyRule> {
    if !configured.contains(&provider) {
        if configured.is_empty() {
            bail!(
                "provider '{provider}' is not configured: the config has no [ai.providers] entries"
            );
        }
        bail!(
            "provider '{provider}' is not configured; known providers: {}",
            configured.join(", ")
        );
    }
    let mut providers = policy
        .list_rules(Some(account_id))?
        .into_iter()
        .find(|rule| rule.sender_pattern.is_none() && rule.folder_pattern.is_none())
        .map(|rule| rule.providers)
        .unwrap_or_default();
    if !providers.iter().any(|p| p == provider) {
        providers.push(provider.to_owned());
    }
    Ok(policy.upsert_rule(&NewRule::for_account(account_id, providers))?)
}

/// Connects, authenticates and checks the configured folders. Returns the report text.
async fn test_connection(account: &Account, secrets: &Secrets) -> anyhow::Result<String> {
    let cfg = &account.config;
    let credentials = load_credentials(account, secrets)?;
    let mut source = ImapSource::connect(cfg, &credentials).await?;
    let folders = source.list_folders().await;
    source.close().await;
    let folders = folders?;

    let mut out = format!(
        "connected to {}:{} ({}) and signed in as {}\n{} folder(s) on the server\n",
        cfg.host,
        cfg.port,
        cfg.security,
        cfg.username,
        folders.len()
    );
    let mut missing = Vec::new();
    for wanted in &cfg.folders {
        let found = folders.iter().any(|f| {
            f.selectable
                && (f.name == *wanted
                    || (wanted.eq_ignore_ascii_case("inbox")
                        && f.name.eq_ignore_ascii_case("inbox")))
        });
        let _ = writeln!(
            out,
            "  {wanted}: {}",
            if found { "ok" } else { "NOT FOUND" }
        );
        if !found {
            missing.push(wanted.as_str());
        }
    }
    if !missing.is_empty() {
        bail!(
            "{out}configured folder(s) missing on the server: {}",
            missing.join(", ")
        );
    }
    Ok(out.trim_end().to_owned())
}

/// Text of `accounts list`. `writeback_on` are the ids of the accounts that write labels back.
pub fn render_account_list(
    accounts: &[Account],
    rules: &[PolicyRule],
    writeback_on: &[i64],
) -> String {
    if accounts.is_empty() {
        return "no accounts yet; add one with `gleaner accounts add`\n".to_owned();
    }
    let mut out = String::new();
    for account in accounts {
        let cfg = &account.config;
        let own: Vec<&PolicyRule> = rules
            .iter()
            .filter(|r| r.account_id == account.id)
            .collect();
        let _ = writeln!(
            out,
            "{id}\t{name}\t{email}\t{host}:{port} ({security})\tfolders: {folders}\tlast sync: {sync}\tAI: {ai}\tlabel write-back: {writeback}{error}",
            id = account.id,
            name = cfg.name,
            email = cfg.email,
            host = cfg.host,
            port = cfg.port,
            security = cfg.security,
            folders = cfg.folders.join(","),
            sync = account.last_sync_at.as_deref().unwrap_or("never"),
            ai = describe_policy(&own),
            writeback = if writeback_on.contains(&account.id) {
                "on"
            } else {
                "off"
            },
            error = account
                .last_error
                .as_deref()
                .map(|e| format!("\tlast error: {e}"))
                .unwrap_or_default(),
        );
    }
    out
}

fn describe_policy(rules: &[&PolicyRule]) -> String {
    if rules.is_empty() {
        return "blocked (no rule)".to_owned();
    }
    let wide = rules
        .iter()
        .find(|r| r.sender_pattern.is_none() && r.folder_pattern.is_none());
    let narrower = rules.len() - usize::from(wide.is_some());
    let base = match wide {
        Some(rule) if rule.providers.is_empty() => "blocked".to_owned(),
        Some(rule) => format!("allowed: {}", rule.providers.join(", ")),
        None => "blocked unless a narrower rule allows".to_owned(),
    };
    if narrower > 0 {
        format!("{base} (+{narrower} narrower rule(s))")
    } else {
        base
    }
}

struct AddInput {
    config: AccountConfig,
    password: String,
}

/// Fills in whatever `accounts add` was not told on the command line by prompting.
fn collect_add_input(args: AddArgs) -> anyhow::Result<AddInput> {
    // With --password-stdin the terminal is not free for questions.
    let interactive = !args.password_stdin;
    let ask = |given: Option<String>, label: &str, default: Option<&str>| {
        ask(given, label, default, interactive)
    };
    let name = ask(args.name, "Account name (for example work)", None)?;
    let email = ask(args.email, "Email address", None)?;
    let host = ask(args.host, "IMAP host (for example imap.example.com)", None)?;
    let security: Security = ask(
        args.security,
        "Connection security (tls, starttls, plain)",
        Some("tls"),
    )?
    .parse()?;
    let port = match args.port {
        Some(port) => port,
        None => {
            let default = security.default_port().to_string();
            ask(None, "Port", Some(&default))?
                .parse::<u16>()
                .context("port must be a number between 1 and 65535")?
        }
    };
    let username = ask(args.username, "Username", Some(&email))?;
    let folders = ask(
        args.folders,
        "Folders to sync, comma-separated",
        Some("INBOX"),
    )?
    .split(',')
    .map(|f| f.trim().to_owned())
    .filter(|f| !f.is_empty())
    .collect();

    let config = AccountConfig {
        name,
        email,
        host,
        port,
        security,
        auth: AuthMethod::Password,
        username,
        folders,
    }
    .normalized();
    // Reject a bad account before asking for the password.
    config.validate()?;

    // Passwords are taken verbatim: only the line ending is removed, never other whitespace.
    let password = if args.password_stdin {
        read_raw_line()?
    } else {
        read_password("App password (stored in the OS keyring)")?
    };
    if password.is_empty() {
        bail!("the password must not be empty");
    }
    Ok(AddInput { config, password })
}

fn ask(
    given: Option<String>,
    label: &str,
    default: Option<&str>,
    interactive: bool,
) -> anyhow::Result<String> {
    if let Some(value) = given {
        return Ok(value);
    }
    if !interactive {
        // Stdin carries the password, so nothing can be asked: use the default or fail.
        return default
            .map(str::to_owned)
            .with_context(|| format!("{label} is required (pass it as an option)"));
    }
    loop {
        match default {
            Some(default) => eprint!("{label} [{default}]: "),
            None => eprint!("{label}: "),
        }
        std::io::stderr().flush().ok();
        let line = read_line()?;
        if !line.is_empty() {
            return Ok(line);
        }
        if let Some(default) = default {
            return Ok(default.to_owned());
        }
    }
}

/// Reads one answer, trimmed of surrounding whitespace.
fn read_line() -> anyhow::Result<String> {
    Ok(read_raw_line()?.trim().to_owned())
}

/// Reads one line from stdin and strips only its line ending (LF or CRLF).
fn read_raw_line() -> anyhow::Result<String> {
    read_raw_line_from(std::io::stdin().lock())
}

fn read_raw_line_from(mut reader: impl BufRead) -> anyhow::Result<String> {
    let mut line = String::new();
    let read = reader.read_line(&mut line)?;
    if read == 0 {
        bail!("input ended before all answers were given");
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// Reads a password without echoing it where the platform allows (Unix terminals via `stty`,
/// Windows consoles via the console mode). Elsewhere the input is visible, which is said up
/// front. The password is returned verbatim apart from its line ending.
fn read_password(label: &str) -> anyhow::Result<String> {
    let interactive = std::io::stdin().is_terminal();
    let hidden = interactive && set_echo(false);
    if interactive && !hidden {
        eprintln!("note: this terminal cannot hide input; the password will be visible");
    }
    eprint!("{label}: ");
    std::io::stderr().flush().ok();
    let result = read_raw_line();
    if hidden {
        set_echo(true);
        eprintln!();
    }
    result
}

#[cfg(unix)]
fn set_echo(on: bool) -> bool {
    std::process::Command::new("stty")
        .arg(if on { "echo" } else { "-echo" })
        .stdin(std::process::Stdio::inherit())
        .status()
        .is_ok_and(|status| status.success())
}

/// Windows console: toggles `ENABLE_ECHO_INPUT` on the stdin console handle. Returns `false`
/// when stdin is not a console, so the caller can say the input stays visible.
#[cfg(windows)]
fn set_echo(on: bool) -> bool {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const ENABLE_ECHO_INPUT: u32 = 0x0004;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
    }

    let handle = std::io::stdin().as_raw_handle();
    let mut mode: u32 = 0;
    // SAFETY: `handle` is the process's stdin handle, valid for the duration of the call, and
    // `mode` is a live, writable `u32`. Both functions only read or write the console mode.
    unsafe {
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        let new_mode = if on {
            mode | ENABLE_ECHO_INPUT
        } else {
            mode & !ENABLE_ECHO_INPUT
        };
        SetConsoleMode(handle, new_mode) != 0
    }
}

#[cfg(not(any(unix, windows)))]
fn set_echo(_on: bool) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaner_core::Database;
    use gleaner_core::secrets::keys;

    fn setup_config() -> AccountConfig {
        AccountConfig {
            name: "work".to_owned(),
            email: "me@example.com".to_owned(),
            host: "imap.example.com".to_owned(),
            port: 993,
            security: Security::Tls,
            auth: AuthMethod::Password,
            username: "me@example.com".to_owned(),
            folders: vec!["INBOX".to_owned()],
        }
    }

    fn setup() -> (MailStore, PolicyStore, Account) {
        let db = Database::open_in_memory().expect("db");
        let store = MailStore::new(db.clone());
        let account = store.insert_account(&setup_config()).expect("account");
        (store, PolicyStore::new(db), account)
    }

    #[test]
    fn raw_line_keeps_surrounding_whitespace_and_drops_only_the_line_ending() {
        let read = |input: &str| read_raw_line_from(input.as_bytes()).expect("line");
        assert_eq!(read("  pass word \n"), "  pass word ");
        assert_eq!(read(" secret\r\n"), " secret");
        assert_eq!(read("no-newline"), "no-newline");
        assert_eq!(read("first\nsecond\n"), "first");
        assert!(read_raw_line_from("".as_bytes()).is_err());
    }

    #[test]
    fn allow_adds_providers_to_the_account_wide_rule() {
        let (_store, policy, account) = setup();
        let configured = ["local", "cloud"];

        let first = allow_provider(&policy, account.id, "local", &configured).expect("allow");
        assert_eq!(first.providers, ["local"]);
        let second = allow_provider(&policy, account.id, "cloud", &configured).expect("allow");
        assert_eq!(second.providers, ["cloud", "local"]);
        // Allowing twice changes nothing.
        let again = allow_provider(&policy, account.id, "cloud", &configured).expect("allow");
        assert_eq!(again.providers, ["cloud", "local"]);
        assert_eq!(policy.list_rules(Some(account.id)).unwrap().len(), 1);

        let decision = policy.evaluate(account.id, "x@y.z", "INBOX").unwrap();
        assert!(decision.permits("local") && decision.permits("cloud"));
    }

    #[test]
    fn allow_rejects_a_provider_that_is_not_configured() {
        let (_store, policy, account) = setup();

        let err = allow_provider(&policy, account.id, "typo", &["local"]).expect_err("rejected");
        assert!(err.to_string().contains("known providers: local"), "{err}");
        let err = allow_provider(&policy, account.id, "local", &[]).expect_err("rejected");
        assert!(err.to_string().contains("no [ai.providers]"), "{err}");
        assert!(policy.list_rules(Some(account.id)).unwrap().is_empty());
    }

    #[test]
    fn list_shows_blocked_by_default_and_allowed_providers_after_allow() {
        let (store, policy, account) = setup();
        let text = render_account_list(&store.list_accounts().unwrap(), &[], &[]);
        assert!(text.contains("work"), "{text}");
        assert!(text.contains("imap.example.com:993 (tls)"), "{text}");
        assert!(text.contains("AI: blocked (no rule)"), "{text}");
        assert!(text.contains("last sync: never"), "{text}");

        allow_provider(&policy, account.id, "local", &["local"]).unwrap();
        policy
            .upsert_rule(&NewRule {
                account_id: account.id,
                sender_pattern: Some("@hr.example.com".to_owned()),
                folder_pattern: None,
                providers: vec![],
            })
            .unwrap();
        let rules = policy.list_rules(None).unwrap();
        let text = render_account_list(&store.list_accounts().unwrap(), &rules, &[]);
        assert!(
            text.contains("allowed: local (+1 narrower rule(s))"),
            "{text}"
        );
    }

    #[test]
    fn only_yes_confirms_a_removal() {
        for yes in ["y", "Y", "yes", " YES \n"] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "n", "no", "yep", "ye", "1"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }

    #[test]
    fn removal_without_a_terminal_and_without_yes_is_refused() {
        let (_store, _policy, account) = setup();
        let err = confirm_removal(&account, false).expect_err("refused");
        assert!(err.to_string().contains("--yes"), "{err}");
    }

    #[test]
    fn remove_command_parses_with_and_without_yes() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            let cli = crate::cli::Cli::try_parse_from(args).expect("parses");
            let crate::cli::Command::Accounts(args) = cli.command else {
                panic!("not accounts");
            };
            args.command
        };
        for (args, expected_yes) in [
            (&["gleaner", "accounts", "remove", "3"][..], false),
            (&["gleaner", "accounts", "remove", "3", "--yes"], true),
            (&["gleaner", "accounts", "remove", "3", "-y"], true),
        ] {
            let AccountsCommand::Remove { id, yes } = parse(args) else {
                panic!("not remove");
            };
            assert_eq!((id, yes), (3, expected_yes), "{args:?}");
        }
        for bad in [
            &["gleaner", "accounts", "remove"][..],
            &["gleaner", "accounts", "remove", "x"],
        ] {
            assert!(crate::cli::Cli::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }

    /// Stores one triaged message with a draft and a write-back record for the account and
    /// returns the message id.
    fn fill_account(db: &Database, store: &MailStore, account_id: i64) -> i64 {
        let batch = gleaner_mail::FetchBatch {
            uid_validity: 1,
            reset: false,
            checkpoint: gleaner_mail::Checkpoint {
                uid_validity: 1,
                last_uid: 1,
            },
            messages: vec![gleaner_mail::FetchedMessage {
                uid: 1,
                size: 10,
                seen: false,
                received_at: Some("2026-11-26T10:00:00Z".to_owned()),
                message: gleaner_mail::parse::ParsedMessage {
                    subject: "Hello".to_owned(),
                    from_addr: "boss@example.com".to_owned(),
                    body_text: "body".to_owned(),
                    ..Default::default()
                },
            }],
            has_more: false,
        };
        store
            .apply_batch(account_id, "INBOX", &batch)
            .expect("apply");
        let message_id = store.list_messages(account_id, 10).expect("list")[0].id;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO mail_triage (message_id, status, category, attempts, triaged_at)
                 VALUES (?1, 'done', 'urgent', 1, '2026-11-27T10:00:00Z')",
                [message_id],
            )?;
            conn.execute(
                "INSERT INTO mail_drafts (message_id, subject, body, provider)
                 VALUES (?1, 'Re: Hello', 'draft body', 'local')",
                [message_id],
            )?;
            conn.execute(
                "INSERT INTO mail_writeback
                     (message_id, status, category, written_category, uid, uid_validity,
                      applied_at)
                 VALUES (?1, 'applied', 'urgent', 'urgent', 1, 1, '2026-11-27T10:00:00Z')",
                [message_id],
            )?;
            Ok(())
        })
        .expect("rows");
        WritebackStore::new(store)
            .set_enabled(account_id, true)
            .expect("writeback switch");
        message_id
    }

    fn add_digest(db: &Database, day: &str, provider: &str, message_ids: &[i64]) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO mail_digests (day, provider, overview, message_ids)
                 VALUES (?1, ?2, 'AI summary', ?3)",
                (day, provider, serde_json::to_string(message_ids).unwrap()),
            )?;
            Ok(())
        })
        .expect("digest");
    }

    fn count(db: &Database, table: &str) -> i64 {
        db.with_conn(|conn| {
            Ok(
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })?,
            )
        })
        .expect("count")
    }

    #[test]
    fn remove_deletes_the_account_its_data_and_its_secrets_but_not_other_accounts() {
        let db = Database::open_in_memory().expect("db");
        let store = MailStore::new(db.clone());
        let policy = PolicyStore::new(db.clone());
        let secrets = Secrets::in_memory();
        let gone = add_account(&store, &secrets, setup_config(), "pw-gone").expect("add");
        let mut other_config = setup_config();
        other_config.name = "home".to_owned();
        let kept = add_account(&store, &secrets, other_config, "pw-kept").expect("add");
        let mut message_ids = Vec::new();
        for account in [&gone, &kept] {
            message_ids.push(fill_account(&db, &store, account.id));
            allow_provider(&policy, account.id, "local", &["local"]).expect("rule");
        }
        let (gone_message, kept_message) = (message_ids[0], message_ids[1]);
        // Yesterday's digest covers only the removed account, today's covers both, and an
        // older one only the account that stays.
        add_digest(&db, "2026-11-25", "local", &[gone_message]);
        add_digest(&db, "2026-11-26", "local", &[kept_message, gone_message]);
        add_digest(&db, "2026-11-24", "local", &[kept_message]);
        secrets
            .set(&keys::account_refresh_token(gone.id), "refresh-gone")
            .expect("token");

        let text = remove_with_secrets(&store, &secrets, &gone).expect("remove");

        assert!(text.contains("1 stored message(s)"), "{text}");
        assert!(text.contains("2 daily digest(s)"), "{text}");
        assert!(text.contains("still there"), "{text}");
        assert!(store.get_account(gone.id).unwrap().is_none());
        assert_eq!(store.count_messages(gone.id).unwrap(), 0);
        assert!(policy.list_rules(Some(gone.id)).unwrap().is_empty());
        assert!(!WritebackStore::new(&store).is_enabled(gone.id).unwrap());
        assert_eq!(secrets.get(&keys::account_password(gone.id)).unwrap(), None);
        assert_eq!(
            secrets.get(&keys::account_refresh_token(gone.id)).unwrap(),
            None
        );

        // Everything that hung off the removed account's message went with it; the other
        // account is intact, secrets included.
        for table in [
            "mail_accounts",
            "mail_messages",
            "mail_triage",
            "mail_drafts",
            "mail_writeback",
            "mail_writeback_accounts",
            "mail_policy_rules",
        ] {
            assert_eq!(count(&db, table), 1, "{table}");
        }
        assert_eq!(
            secrets.get(&keys::account_password(kept.id)).unwrap(),
            Some("pw-kept".to_owned())
        );

        // Both digests that included the removed account's mail are gone, including the one
        // it shared with the other account; the digest of the other account alone stays.
        let days: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn.prepare("SELECT day FROM mail_digests ORDER BY day")?;
                let mut days = Vec::new();
                for day in stmt.query_map([], |row| row.get::<_, String>(0))? {
                    days.push(day?);
                }
                Ok(days)
            })
            .expect("days");
        assert_eq!(days, ["2026-11-24"]);
    }

    #[test]
    fn a_keyring_failure_keeps_the_account_and_the_command_can_be_repeated() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Flaky(Secrets, AtomicBool);
        impl gleaner_core::secrets::SecretBackend for Flaky {
            fn set(&self, key: &str, value: &str) -> gleaner_core::Result<()> {
                self.0.set(key, value)
            }
            fn get(&self, key: &str) -> gleaner_core::Result<Option<String>> {
                self.0.get(key)
            }
            fn delete(&self, key: &str) -> gleaner_core::Result<()> {
                if self.1.load(Ordering::SeqCst) {
                    return Err(gleaner_core::Error::Secrets("keyring is locked".to_owned()));
                }
                self.0.delete(key)
            }
        }

        let db = Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        let backend = Arc::new(Flaky(Secrets::in_memory(), AtomicBool::new(false)));
        let secrets = Secrets::with_backend(backend.clone());
        let account = add_account(&store, &secrets, setup_config(), "pw").expect("add");

        backend.1.store(true, Ordering::SeqCst);
        let err = remove_with_secrets(&store, &secrets, &account).expect_err("locked");
        assert!(err.to_string().contains("run the command again"), "{err}");
        assert!(store.get_account(account.id).unwrap().is_some());
        assert!(
            secrets
                .get(&keys::account_password(account.id))
                .unwrap()
                .is_some()
        );

        backend.1.store(false, Ordering::SeqCst);
        remove_with_secrets(&store, &secrets, &account).expect("second try");
        assert!(store.get_account(account.id).unwrap().is_none());
        assert_eq!(
            secrets.get(&keys::account_password(account.id)).unwrap(),
            None
        );
    }

    #[test]
    fn remove_does_not_fail_when_the_keyring_has_no_entry() {
        let db = Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        // An account whose password was never stored (or was deleted by hand).
        let account = store.insert_account(&setup_config()).expect("account");
        let secrets = Secrets::in_memory();

        remove_with_secrets(&store, &secrets, &account).expect("remove");

        assert!(store.get_account(account.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn the_remove_command_rejects_an_unknown_account() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = AppPaths::from_dirs(dir.path().join("config"), dir.path().join("data"));
        let err = run(
            &paths,
            AccountsArgs {
                command: AccountsCommand::Remove { id: 999, yes: true },
            },
        )
        .await
        .expect_err("unknown account");
        assert!(err.to_string().contains("accounts list"), "{err}");
    }

    #[test]
    fn empty_list_points_to_add() {
        assert!(render_account_list(&[], &[], &[]).contains("gleaner accounts add"));
    }

    #[test]
    fn list_shows_whether_label_writeback_is_on() {
        let (store, _, account) = setup();
        let accounts = store.list_accounts().unwrap();

        let off = render_account_list(&accounts, &[], &[]);
        assert!(off.contains("label write-back: off"), "{off}");
        let on = render_account_list(&accounts, &[], &[account.id]);
        assert!(on.contains("label write-back: on"), "{on}");
    }

    #[test]
    fn writeback_command_parses_on_and_off_and_rejects_anything_else() {
        use clap::Parser;
        for (word, expected) in [("on", Switch::On), ("off", Switch::Off)] {
            let cli =
                crate::cli::Cli::try_parse_from(["gleaner", "accounts", "writeback", "2", word])
                    .expect("parses");
            let crate::cli::Command::Accounts(args) = cli.command else {
                panic!("not accounts");
            };
            let AccountsCommand::Writeback { id, state } = args.command else {
                panic!("not writeback");
            };
            assert_eq!((id, state), (2, expected));
        }
        for bad in [
            &["gleaner", "accounts", "writeback", "2"][..],
            &["gleaner", "accounts", "writeback", "2", "maybe"],
            &["gleaner", "accounts", "writeback", "x", "on"],
        ] {
            assert!(crate::cli::Cli::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn the_writeback_command_flips_the_stored_switch_and_list_shows_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = AppPaths::from_dirs(dir.path().join("config"), dir.path().join("data"));
        paths.ensure_dirs().expect("dirs");
        let db = Database::open(&paths.database_file()).expect("db");
        let store = MailStore::new(db);
        let account = store.insert_account(&setup_config()).expect("account");
        let writeback = WritebackStore::new(&store);
        assert!(!writeback.is_enabled(account.id).unwrap(), "off by default");

        let command = |state| AccountsArgs {
            command: AccountsCommand::Writeback {
                id: account.id,
                state,
            },
        };
        run(&paths, command(Switch::On)).await.expect("on");
        assert!(writeback.is_enabled(account.id).unwrap());
        let on = render_account_list(&store.list_accounts().unwrap(), &[], &[account.id]);
        assert!(on.contains("label write-back: on"), "{on}");

        run(&paths, command(Switch::Off)).await.expect("off");
        assert!(!writeback.is_enabled(account.id).unwrap());

        // An unknown account is an error that points at `accounts list`.
        let err = run(
            &paths,
            AccountsArgs {
                command: AccountsCommand::Writeback {
                    id: 999,
                    state: Switch::On,
                },
            },
        )
        .await
        .expect_err("unknown account");
        assert!(err.to_string().contains("accounts list"), "{err}");
    }

    #[test]
    fn add_options_parse() {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from([
            "gleaner",
            "accounts",
            "add",
            "--name",
            "gm",
            "--host",
            "localhost",
            "--security",
            "plain",
            "--port",
            "3143",
            "--password-stdin",
        ])
        .expect("parses");
        let crate::cli::Command::Accounts(args) = cli.command else {
            panic!("not accounts");
        };
        let AccountsCommand::Add(add) = args.command else {
            panic!("not add");
        };
        assert_eq!(add.name.as_deref(), Some("gm"));
        assert_eq!(add.port, Some(3143));
        assert!(add.password_stdin);
    }
}
