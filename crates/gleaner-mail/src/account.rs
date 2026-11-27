//! Mail account model: connection settings, validation and credential lookup.
//!
//! Accounts live in the database (`mail_accounts`); the password lives only in the OS keyring
//! under [`secrets::keys::account_password`](gleaner_core::secrets::keys::account_password).

use std::fmt;
use std::str::FromStr;

use gleaner_core::Secrets;
use gleaner_core::secrets::keys;

use crate::store::MailStore;
use crate::{Error, Result};

/// How the connection to the IMAP server is secured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    /// TLS from the first byte (port 993).
    Tls,
    /// Plain connection upgraded with `STARTTLS` (port 143).
    StartTls,
    /// No encryption. Accepted only for `localhost` / `127.0.0.1` (test servers).
    Plain,
}

impl Security {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tls => "tls",
            Self::StartTls => "starttls",
            Self::Plain => "plain",
        }
    }

    /// The conventional IMAP port for this mode.
    pub fn default_port(self) -> u16 {
        match self {
            Self::Tls => 993,
            Self::StartTls | Self::Plain => 143,
        }
    }
}

impl FromStr for Security {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "tls" => Ok(Self::Tls),
            "starttls" => Ok(Self::StartTls),
            "plain" => Ok(Self::Plain),
            _ => Err(Error::InvalidAccount(
                "security must be one of: tls, starttls, plain".to_owned(),
            )),
        }
    }
}

impl fmt::Display for Security {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the client proves its identity. The extension point for OAuth (phase 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    /// `LOGIN` with an (app) password from the keyring.
    Password,
    /// SASL `XOAUTH2` with an access token. The connection code is ready; token acquisition
    /// is not implemented yet.
    Xoauth2,
}

impl AuthMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Xoauth2 => "xoauth2",
        }
    }
}

impl FromStr for AuthMethod {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "password" => Ok(Self::Password),
            "xoauth2" => Ok(Self::Xoauth2),
            _ => Err(Error::InvalidAccount(
                "auth method must be one of: password, xoauth2".to_owned(),
            )),
        }
    }
}

/// Connection settings of one account (everything except the secret).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountConfig {
    /// Short display name, unique per installation.
    pub name: String,
    /// The mailbox's own address (also used as the sender of drafts later).
    pub email: String,
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub auth: AuthMethod,
    /// Login name; often the same as `email`.
    pub username: String,
    /// Folders to sync. Names as the server reports them.
    pub folders: Vec<String>,
}

/// Hosts that may use an unencrypted connection.
const PLAIN_ALLOWED_HOSTS: [&str; 2] = ["localhost", "127.0.0.1"];

impl AccountConfig {
    /// Checks every field. Called when an account is added and again before connecting.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() || self.name.chars().count() > 64 || has_control(&self.name)
        {
            return invalid("name must be 1-64 characters without control characters");
        }
        if self.email.len() > 254
            || has_control(&self.email)
            || self.email.chars().any(char::is_whitespace)
            || !self
                .email
                .split_once('@')
                .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
        {
            return invalid("email must look like name@host");
        }
        validate_host(&self.host)?;
        if self.port == 0 {
            return invalid("port must be between 1 and 65535");
        }
        if self.security == Security::Plain && !is_plain_allowed_host(&self.host) {
            return invalid(
                "plain (unencrypted) connections are only allowed for localhost and 127.0.0.1; \
                 use tls or starttls",
            );
        }
        if self.username.is_empty() || self.username.len() > 254 || has_control(&self.username) {
            return invalid("username must be 1-254 characters without control characters");
        }
        if self.folders.is_empty() {
            return invalid("at least one folder is required");
        }
        for folder in &self.folders {
            if folder.is_empty() || folder.len() > 255 || has_control(folder) {
                return invalid("folder names must be 1-255 characters without control characters");
            }
        }
        Ok(())
    }

    /// Lowercases host and email, trims the name and drops duplicate folders.
    pub fn normalized(mut self) -> Self {
        self.name = self.name.trim().to_owned();
        self.email = self.email.trim().to_ascii_lowercase();
        self.host = self.host.trim().to_ascii_lowercase();
        self.username = self.username.trim().to_owned();
        let mut seen: Vec<String> = Vec::new();
        for folder in self.folders.drain(..) {
            let folder = folder.trim().to_owned();
            if !folder.is_empty() && !seen.contains(&folder) {
                seen.push(folder);
            }
        }
        self.folders = seen;
        self
    }
}

/// `true` when `host` may be reached without encryption.
pub fn is_plain_allowed_host(host: &str) -> bool {
    PLAIN_ALLOWED_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

fn validate_host(host: &str) -> Result<()> {
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_');
    if valid {
        Ok(())
    } else {
        invalid("host must be a DNS name or IPv4 address")
    }
}

fn has_control(value: &str) -> bool {
    value.chars().any(char::is_control)
}

fn invalid<T>(message: &str) -> Result<T> {
    Err(Error::InvalidAccount(message.to_owned()))
}

/// A stored account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: i64,
    pub config: AccountConfig,
    pub enabled: bool,
    /// Last successful sync, RFC 3339 UTC.
    pub last_sync_at: Option<String>,
    /// Error text of the last failed sync, cleared by the next success.
    pub last_error: Option<String>,
}

/// What a source needs to authenticate.
#[derive(Clone)]
pub enum Credentials {
    Password(String),
    /// OAuth 2.0 access token for `XOAUTH2`.
    OAuthToken(String),
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Password(_) => f.write_str("Credentials::Password(<redacted>)"),
            Self::OAuthToken(_) => f.write_str("Credentials::OAuthToken(<redacted>)"),
        }
    }
}

/// Reads the credentials of `account` from the secret store.
pub fn load_credentials(account: &Account, secrets: &Secrets) -> Result<Credentials> {
    match account.config.auth {
        AuthMethod::Password => secrets
            .get(&keys::account_password(account.id))?
            .map(Credentials::Password)
            .ok_or_else(|| {
                Error::Auth(format!(
                    "no password stored for account {}; run `gleaner accounts add` again",
                    account.id
                ))
            }),
        AuthMethod::Xoauth2 => Err(Error::Unsupported(
            "OAuth sign-in (access token acquisition) is not implemented yet",
        )),
    }
}

/// Validates and stores a new account and puts its password into the secret store.
///
/// If the secret cannot be stored the account row is removed again, so no account without a
/// password is left behind.
pub fn add_account(
    store: &MailStore,
    secrets: &Secrets,
    config: AccountConfig,
    password: &str,
) -> Result<Account> {
    let config = config.normalized();
    config.validate()?;
    if password.is_empty() {
        return invalid("password must not be empty");
    }
    let account = store.insert_account(&config)?;
    if let Err(err) = secrets.set(&keys::account_password(account.id), password) {
        store.delete_account(account.id)?;
        return Err(err.into());
    }
    Ok(account)
}

/// Removes an account, its messages and rules, the daily digests written from its mail, and
/// its stored secrets. Returns how many digests were removed.
///
/// The secrets go first: if the secret store fails, the account is still there and the removal
/// can simply be run again. The other way round a failing keyring would leave a password
/// behind that nothing points to any more. Removing an absent secret is not an error.
pub fn remove_account(store: &MailStore, secrets: &Secrets, account_id: i64) -> Result<usize> {
    if store.get_account(account_id)?.is_none() {
        return Err(Error::AccountNotFound(account_id));
    }
    secrets.delete(&keys::account_password(account_id))?;
    secrets.delete(&keys::account_refresh_token(account_id))?;
    store.delete_account(account_id)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> AccountConfig {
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

    #[test]
    fn a_normal_tls_account_is_valid() {
        sample().validate().expect("valid");
    }

    #[test]
    fn plain_is_accepted_for_loopback_hosts_only() {
        for host in ["localhost", "127.0.0.1", "LOCALHOST"] {
            let config = AccountConfig {
                host: host.to_owned(),
                security: Security::Plain,
                port: 3143,
                ..sample()
            };
            config.validate().unwrap_or_else(|e| panic!("{host}: {e}"));
        }
        for host in [
            "imap.example.com",
            "localhost.example.com",
            "127.0.0.2",
            "10.0.0.5",
            "localhost.",
            "evil-localhost",
        ] {
            let config = AccountConfig {
                host: host.to_owned(),
                security: Security::Plain,
                ..sample()
            };
            let err = config.validate().expect_err(host);
            assert!(matches!(err, Error::InvalidAccount(_)), "{host}: {err}");
            assert!(err.to_string().contains("plain"), "{host}: {err}");
        }
    }

    #[test]
    fn starttls_and_tls_are_allowed_on_any_host() {
        for security in [Security::Tls, Security::StartTls] {
            AccountConfig {
                security,
                ..sample()
            }
            .validate()
            .expect("valid");
        }
    }

    #[test]
    fn malformed_fields_are_rejected() {
        let cases: Vec<AccountConfig> = vec![
            AccountConfig {
                name: " ".to_owned(),
                ..sample()
            },
            AccountConfig {
                email: "not-an-address".to_owned(),
                ..sample()
            },
            AccountConfig {
                host: "bad host".to_owned(),
                ..sample()
            },
            AccountConfig {
                host: "a/b".to_owned(),
                ..sample()
            },
            AccountConfig {
                port: 0,
                ..sample()
            },
            AccountConfig {
                username: "me\r\nA1 LOGOUT".to_owned(),
                ..sample()
            },
            AccountConfig {
                folders: vec![],
                ..sample()
            },
            AccountConfig {
                folders: vec!["INBOX\r\nA2 DELETE x".to_owned()],
                ..sample()
            },
        ];
        for config in cases {
            assert!(config.validate().is_err(), "{config:?}");
        }
    }

    #[test]
    fn normalization_lowercases_host_and_dedupes_folders() {
        let config = AccountConfig {
            host: " IMAP.Example.COM ".to_owned(),
            email: "Me@Example.com".to_owned(),
            folders: vec!["INBOX".to_owned(), " INBOX".to_owned(), "Work".to_owned()],
            ..sample()
        }
        .normalized();
        assert_eq!(config.host, "imap.example.com");
        assert_eq!(config.email, "me@example.com");
        assert_eq!(config.folders, ["INBOX", "Work"]);
    }

    #[test]
    fn security_and_auth_parse_round_trip() {
        for security in [Security::Tls, Security::StartTls, Security::Plain] {
            assert_eq!(security.as_str().parse::<Security>().unwrap(), security);
        }
        for auth in [AuthMethod::Password, AuthMethod::Xoauth2] {
            assert_eq!(auth.as_str().parse::<AuthMethod>().unwrap(), auth);
        }
        assert!("ssl".parse::<Security>().is_err());
    }

    #[test]
    fn credentials_debug_does_not_leak() {
        let text = format!("{:?}", Credentials::Password("hunter2".to_owned()));
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn add_account_stores_password_in_secrets_not_in_database() {
        let db = gleaner_core::Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        let secrets = Secrets::in_memory();

        let account = add_account(&store, &secrets, sample(), "app-password").expect("add");

        assert_eq!(
            secrets
                .get(&keys::account_password(account.id))
                .expect("get")
                .as_deref(),
            Some("app-password")
        );
        match load_credentials(&account, &secrets).expect("credentials") {
            Credentials::Password(p) => assert_eq!(p, "app-password"),
            other => panic!("unexpected {other:?}"),
        }
        // The password is nowhere in the stored account.
        assert!(!format!("{account:?}").contains("app-password"));
    }

    #[test]
    fn add_account_rejects_invalid_config_and_empty_password() {
        let db = gleaner_core::Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        let secrets = Secrets::in_memory();

        let bad = AccountConfig {
            security: Security::Plain,
            ..sample()
        };
        assert!(add_account(&store, &secrets, bad, "pw").is_err());
        assert!(add_account(&store, &secrets, sample(), "").is_err());
        assert!(store.list_accounts().expect("list").is_empty());
    }

    #[test]
    fn missing_password_is_an_auth_error_and_oauth_is_unsupported() {
        let db = gleaner_core::Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        let account = store.insert_account(&sample()).expect("insert");
        let secrets = Secrets::in_memory();
        assert!(matches!(
            load_credentials(&account, &secrets),
            Err(Error::Auth(_))
        ));

        let oauth = Account {
            config: AccountConfig {
                auth: AuthMethod::Xoauth2,
                ..sample()
            },
            ..account
        };
        assert!(matches!(
            load_credentials(&oauth, &secrets),
            Err(Error::Unsupported(_))
        ));
    }

    /// A secret store whose `delete` fails while `broken` is set.
    struct FlakyBackend {
        inner: Secrets,
        broken: std::sync::atomic::AtomicBool,
    }

    impl gleaner_core::secrets::SecretBackend for FlakyBackend {
        fn set(&self, key: &str, value: &str) -> gleaner_core::Result<()> {
            self.inner.set(key, value)
        }
        fn get(&self, key: &str) -> gleaner_core::Result<Option<String>> {
            self.inner.get(key)
        }
        fn delete(&self, key: &str) -> gleaner_core::Result<()> {
            if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(gleaner_core::Error::Secrets("keyring is locked".to_owned()));
            }
            self.inner.delete(key)
        }
    }

    #[test]
    fn a_failing_keyring_keeps_the_account_so_the_removal_can_be_repeated() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let db = gleaner_core::Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        let backend = Arc::new(FlakyBackend {
            inner: Secrets::in_memory(),
            broken: AtomicBool::new(false),
        });
        let secrets = Secrets::with_backend(backend.clone());
        let account = add_account(&store, &secrets, sample(), "pw").expect("add");

        backend.broken.store(true, Ordering::SeqCst);
        remove_account(&store, &secrets, account.id).expect_err("keyring is locked");
        assert!(
            store.get_account(account.id).expect("get").is_some(),
            "the account stays so the removal can be run again"
        );
        assert!(
            secrets
                .get(&keys::account_password(account.id))
                .unwrap()
                .is_some()
        );

        backend.broken.store(false, Ordering::SeqCst);
        remove_account(&store, &secrets, account.id).expect("second try");
        assert!(store.get_account(account.id).expect("get").is_none());
        assert_eq!(
            secrets.get(&keys::account_password(account.id)).unwrap(),
            None
        );
    }

    #[test]
    fn removing_an_unknown_account_touches_no_secret() {
        let db = gleaner_core::Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        let secrets = Secrets::in_memory();
        secrets
            .set(&keys::account_password(42), "orphan-pw")
            .unwrap();

        assert!(matches!(
            remove_account(&store, &secrets, 42),
            Err(Error::AccountNotFound(42))
        ));
        assert_eq!(
            secrets.get(&keys::account_password(42)).unwrap(),
            Some("orphan-pw".to_owned())
        );
    }

    #[test]
    fn remove_account_clears_secrets_and_rows() {
        let db = gleaner_core::Database::open_in_memory().expect("db");
        let store = MailStore::new(db);
        let secrets = Secrets::in_memory();
        let account = add_account(&store, &secrets, sample(), "pw").expect("add");

        remove_account(&store, &secrets, account.id).expect("remove");

        assert!(store.get_account(account.id).expect("get").is_none());
        assert_eq!(
            secrets
                .get(&keys::account_password(account.id))
                .expect("get"),
            None
        );
    }
}
