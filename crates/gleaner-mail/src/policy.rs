//! Provider policy (ADR-008): which AI providers may see which mail.
//!
//! A rule belongs to an account and may be narrowed by a sender pattern and/or a folder
//! pattern. It lists the providers allowed for the mail it matches.
//!
//! * **Default deny.** An account without a matching rule has no allowed provider, so its mail
//!   is never sent to any AI. Such mail is stored with `ai_blocked = 1`.
//! * **Account-wide rule is the fallback.** It applies only when no narrower rule (one with a
//!   sender or folder pattern) matches the mail.
//! * **An explicit block always wins.** Every matching narrower rule with an empty provider
//!   list (`providers = []`) decides the outcome, whatever its axis or specificity: no more
//!   specific allow rule, and no rule on the other axis, can open what it closes.
//! * **Allow rules: most specific wins per axis, axes intersect.** Among the matching allow rules
//!   that name a sender, the most specific sender pattern decides the sender axis (an exact
//!   address beats a domain, which beats a wildcard); the same holds for folder patterns on the
//!   folder axis (a literal name beats a glob). Rules that tie on an axis are intersected, and
//!   so are the two axes: a sender allow never widens a folder rule, nor the reverse.
//! * **An empty provider list is an explicit block**, useful to carve an exception out of a
//!   broader allow rule.
//! * `evaluate` is the single gate: every AI call on mail content must pass it first.
//!
//! Sender patterns are case-insensitive globs where `*` matches any run of characters;
//! `@example.com` is shorthand for `*@example.com`. Folder patterns are case-sensitive globs
//! (`INBOX` is matched case-insensitively, as IMAP requires).

use rusqlite::{Connection, OptionalExtension, params};

use gleaner_core::Database;

use crate::parse::normalize_address;
use crate::{Error, Result};

/// Most providers one rule may list.
const MAX_PROVIDERS_PER_RULE: usize = 32;

/// A stored rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRule {
    pub id: i64,
    pub account_id: i64,
    /// `None` matches every sender.
    pub sender_pattern: Option<String>,
    /// `None` matches every folder.
    pub folder_pattern: Option<String>,
    /// Provider names allowed for matching mail; empty blocks.
    pub providers: Vec<String>,
}

/// A rule to create or replace. Identified by `(account_id, sender_pattern, folder_pattern)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRule {
    pub account_id: i64,
    pub sender_pattern: Option<String>,
    pub folder_pattern: Option<String>,
    pub providers: Vec<String>,
}

impl NewRule {
    /// An account-wide rule.
    pub fn for_account(account_id: i64, providers: Vec<String>) -> Self {
        Self {
            account_id,
            sender_pattern: None,
            folder_pattern: None,
            providers,
        }
    }
}

/// Outcome of [`PolicyStore::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PolicyDecision {
    /// Providers that may process the mail, sorted. Empty means the mail must not go to AI.
    pub allowed_providers: Vec<String>,
    /// Rules that decided the outcome (empty when nothing matched).
    pub rule_ids: Vec<i64>,
}

impl PolicyDecision {
    /// `true` when at least one provider may process the mail.
    pub fn is_allowed(&self) -> bool {
        !self.allowed_providers.is_empty()
    }

    /// `true` when `provider` specifically may process the mail.
    pub fn permits(&self, provider: &str) -> bool {
        self.allowed_providers.iter().any(|p| p == provider)
    }
}

/// Read/write access to the rules.
#[derive(Clone)]
pub struct PolicyStore {
    db: Database,
}

impl PolicyStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// Lists rules, optionally of one account, ordered by id.
    pub fn list_rules(&self, account_id: Option<i64>) -> Result<Vec<PolicyRule>> {
        crate::run_db(&self.db, |conn| load_rules(conn, account_id))
    }

    /// Creates the rule, or replaces the providers of the rule with the same scope.
    ///
    /// Messages already stored for the account get their `ai_blocked` flag recomputed.
    pub fn upsert_rule(&self, rule: &NewRule) -> Result<PolicyRule> {
        self.write_rule(None, rule)?
            .ok_or_else(|| Error::InvalidRule("rule could not be written".to_owned()))
    }

    /// Edits the rule `rule_id` into `rule` in one transaction: the rule ends up with the new
    /// scope and providers and the old scope is gone. When another rule already has the new
    /// scope, that rule takes the providers and `rule_id` is removed (a scope is unique).
    ///
    /// Returns `None` when `rule_id` does not exist or belongs to another account than
    /// `rule.account_id`; nothing is changed then. Messages of the account get their
    /// `ai_blocked` flag recomputed.
    pub fn replace_rule(&self, rule_id: i64, rule: &NewRule) -> Result<Option<PolicyRule>> {
        self.write_rule(Some(rule_id), rule)
    }

    /// `None` only when `replacing` names a rule that is not an existing rule of the account.
    fn write_rule(&self, replacing: Option<i64>, rule: &NewRule) -> Result<Option<PolicyRule>> {
        let sender = normalize_sender_pattern(rule.sender_pattern.as_deref())?;
        let folder = normalize_folder_pattern(rule.folder_pattern.as_deref())?;
        let providers = normalize_providers(&rule.providers)?;
        let providers_json = serde_json::to_string(&providers)
            .map_err(|e| Error::InvalidRule(format!("cannot encode providers: {e}")))?;

        crate::run_db(&self.db, |conn| {
            let tx = conn.transaction()?;
            if !account_exists(&tx, rule.account_id)? {
                return Err(Error::AccountNotFound(rule.account_id));
            }
            if let Some(old_id) = replacing {
                let owner: Option<i64> = tx
                    .query_row(
                        "SELECT account_id FROM mail_policy_rules WHERE id = ?1",
                        [old_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if owner != Some(rule.account_id) {
                    return Ok(None);
                }
            }
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT id FROM mail_policy_rules
                         WHERE account_id = ?1
                           AND COALESCE(sender_pattern, '') = ?2
                           AND COALESCE(folder_pattern, '') = ?3",
                    params![
                        rule.account_id,
                        sender.as_deref().unwrap_or(""),
                        folder.as_deref().unwrap_or("")
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            // Editing keeps the edited rule's id when the new scope is free; the edited rule is
            // updated in place instead of being deleted and re-created.
            let id = match (existing, replacing) {
                (Some(id), _) => {
                    tx.execute(
                        "UPDATE mail_policy_rules
                             SET providers = ?1, updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                             WHERE id = ?2",
                        params![providers_json, id],
                    )?;
                    id
                }
                (None, Some(old_id)) => {
                    tx.execute(
                        "UPDATE mail_policy_rules
                             SET sender_pattern = ?1, folder_pattern = ?2, providers = ?3,
                                 updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
                             WHERE id = ?4",
                        params![sender, folder, providers_json, old_id],
                    )?;
                    old_id
                }
                (None, None) => {
                    tx.execute(
                        "INSERT INTO mail_policy_rules
                                 (account_id, sender_pattern, folder_pattern, providers)
                             VALUES (?1, ?2, ?3, ?4)",
                        params![rule.account_id, sender, folder, providers_json],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            if let Some(old_id) = replacing.filter(|old_id| *old_id != id) {
                tx.execute("DELETE FROM mail_policy_rules WHERE id = ?1", [old_id])?;
            }
            refresh_ai_blocked(&tx, rule.account_id)?;
            tx.commit()?;
            Ok(Some(PolicyRule {
                id,
                account_id: rule.account_id,
                sender_pattern: sender,
                folder_pattern: folder,
                providers,
            }))
        })
    }

    /// Deletes a rule. Returns `false` when it did not exist.
    ///
    /// Messages of the account get their `ai_blocked` flag recomputed.
    pub fn delete_rule(&self, rule_id: i64) -> Result<bool> {
        crate::run_db(&self.db, |conn| {
            let tx = conn.transaction()?;
            let account_id: Option<i64> = tx
                .query_row(
                    "SELECT account_id FROM mail_policy_rules WHERE id = ?1",
                    [rule_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(account_id) = account_id else {
                return Ok(false);
            };
            tx.execute("DELETE FROM mail_policy_rules WHERE id = ?1", [rule_id])?;
            refresh_ai_blocked(&tx, account_id)?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Decides which providers may process a message from `sender` in `folder`.
    pub fn evaluate(&self, account_id: i64, sender: &str, folder: &str) -> Result<PolicyDecision> {
        crate::run_db(&self.db, |conn| {
            let rules = load_rules(conn, Some(account_id))?;
            Ok(evaluate_rules(&rules, sender, folder))
        })
    }
}

/// Pure rule evaluation, see the module documentation for the semantics.
pub fn evaluate_rules(rules: &[PolicyRule], sender: &str, folder: &str) -> PolicyDecision {
    let sender = normalize_address(sender);
    let folder = canonical_folder(folder);

    let matching: Vec<&PolicyRule> = rules
        .iter()
        .filter(|rule| {
            rule.sender_pattern
                .as_deref()
                .is_none_or(|pattern| sender_matches(pattern, &sender))
                && rule
                    .folder_pattern
                    .as_deref()
                    .is_none_or(|pattern| glob_match(pattern, &folder))
        })
        .collect();

    let has_narrow_rule = matching
        .iter()
        .any(|rule| rule.sender_pattern.is_some() || rule.folder_pattern.is_some());
    let decisive: Vec<&PolicyRule> = if has_narrow_rule {
        // Narrow rules only: the account-wide rule is the fallback.
        let narrow: Vec<&PolicyRule> = matching
            .iter()
            .copied()
            .filter(|rule| rule.sender_pattern.is_some() || rule.folder_pattern.is_some())
            .collect();
        // An explicit block wins regardless of axis or specificity.
        let mut winners: Vec<&PolicyRule> = narrow
            .iter()
            .copied()
            .filter(|rule| rule.providers.is_empty())
            .collect();
        let allows: Vec<&PolicyRule> = narrow
            .iter()
            .copied()
            .filter(|rule| !rule.providers.is_empty())
            .collect();
        let by_axis = [
            axis_winners(&allows, |rule| {
                rule.sender_pattern.as_deref().map(sender_specificity)
            }),
            axis_winners(&allows, |rule| {
                rule.folder_pattern.as_deref().map(folder_specificity)
            }),
        ];
        for rule in by_axis.into_iter().flatten() {
            if !winners.iter().any(|winner| winner.id == rule.id) {
                winners.push(rule);
            }
        }
        winners
    } else {
        matching
    };

    let Some((first, rest)) = decisive.split_first() else {
        return PolicyDecision::default();
    };
    let mut allowed: Vec<String> = first.providers.clone();
    for rule in rest {
        allowed.retain(|provider| rule.providers.contains(provider));
    }
    allowed.sort();
    allowed.dedup();
    let mut rule_ids: Vec<i64> = decisive.iter().map(|rule| rule.id).collect();
    rule_ids.sort_unstable();
    PolicyDecision {
        allowed_providers: allowed,
        rule_ids,
    }
}

/// Of the rules that have a rank on one axis, those sharing the highest rank.
fn axis_winners<'a>(
    matching: &[&'a PolicyRule],
    rank: impl Fn(&PolicyRule) -> Option<u8>,
) -> Vec<&'a PolicyRule> {
    let ranked: Vec<(&PolicyRule, u8)> = matching
        .iter()
        .filter_map(|rule| rank(rule).map(|r| (*rule, r)))
        .collect();
    let Some(best) = ranked.iter().map(|(_, r)| *r).max() else {
        return Vec::new();
    };
    ranked
        .into_iter()
        .filter(|(_, r)| *r == best)
        .map(|(rule, _)| rule)
        .collect()
}

/// Exact address > `@domain` > any other wildcard pattern.
fn sender_specificity(pattern: &str) -> u8 {
    if !pattern.contains('*') && !pattern.starts_with('@') {
        3
    } else if is_domain_pattern(pattern) {
        2
    } else {
        1
    }
}

/// Literal folder name > glob.
fn folder_specificity(pattern: &str) -> u8 {
    if pattern.contains('*') { 1 } else { 2 }
}

/// `@domain` or `*@domain` with a wildcard-free domain.
fn is_domain_pattern(pattern: &str) -> bool {
    let domain = pattern.strip_prefix('*').unwrap_or(pattern);
    domain.starts_with('@') && !domain.contains('*')
}

fn sender_matches(pattern: &str, sender: &str) -> bool {
    if pattern.starts_with('@') {
        glob_match(&format!("*{pattern}"), sender)
    } else {
        glob_match(pattern, sender)
    }
}

/// Glob match where `*` matches any run of characters (including none) and everything else
/// matches literally. Linear-time, no backtracking blow-up.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<usize> = None;
    let mut star_text = 0;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            star_text = t;
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some(star_at) = star {
            p = star_at + 1;
            star_text += 1;
            t = star_text;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// IMAP treats `INBOX` case-insensitively; other folder names are case-sensitive.
fn canonical_folder(folder: &str) -> String {
    if folder.eq_ignore_ascii_case("inbox") {
        "INBOX".to_owned()
    } else {
        folder.to_owned()
    }
}

fn normalize_sender_pattern(pattern: Option<&str>) -> Result<Option<String>> {
    let Some(pattern) = pattern else {
        return Ok(None);
    };
    let pattern = pattern.trim().to_lowercase();
    if pattern.is_empty() {
        return Err(Error::InvalidRule(
            "sender pattern must not be empty; omit it to match every sender".to_owned(),
        ));
    }
    if pattern.len() > 254 || pattern.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Error::InvalidRule(
            "sender pattern must be at most 254 characters without whitespace".to_owned(),
        ));
    }
    Ok(if pattern.chars().all(|c| c == '*') {
        None
    } else {
        Some(pattern)
    })
}

fn normalize_folder_pattern(pattern: Option<&str>) -> Result<Option<String>> {
    let Some(pattern) = pattern else {
        return Ok(None);
    };
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err(Error::InvalidRule(
            "folder pattern must not be empty; omit it to match every folder".to_owned(),
        ));
    }
    if pattern.len() > 255 || pattern.chars().any(char::is_control) {
        return Err(Error::InvalidRule(
            "folder pattern must be at most 255 characters without control characters".to_owned(),
        ));
    }
    Ok(if pattern.chars().all(|c| c == '*') {
        None
    } else {
        Some(canonical_folder(pattern))
    })
}

/// Same naming rule as the `[ai.providers]` config keys.
fn normalize_providers(providers: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for provider in providers {
        let provider = provider.trim();
        let valid = !provider.is_empty()
            && provider.len() <= 64
            && provider
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !valid {
            return Err(Error::InvalidRule(
                "provider names use lowercase letters, digits, '-' and '_'".to_owned(),
            ));
        }
        if !out.iter().any(|p| p == provider) {
            out.push(provider.to_owned());
        }
    }
    if out.len() > MAX_PROVIDERS_PER_RULE {
        return Err(Error::InvalidRule(format!(
            "a rule may list at most {MAX_PROVIDERS_PER_RULE} providers"
        )));
    }
    out.sort();
    Ok(out)
}

fn account_exists(conn: &Connection, account_id: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT 1 FROM mail_accounts WHERE id = ?1",
        [account_id],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
}

/// Loads rules from an open connection (also used inside the message store's transaction).
pub(crate) fn load_rules(conn: &Connection, account_id: Option<i64>) -> Result<Vec<PolicyRule>> {
    let mut stmt = conn.prepare(
        "SELECT id, account_id, sender_pattern, folder_pattern, providers
         FROM mail_policy_rules
         WHERE (?1 IS NULL OR account_id = ?1)
         ORDER BY id",
    )?;
    let rows = stmt.query_map([account_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    let mut rules = Vec::new();
    for row in rows {
        let (id, account_id, sender_pattern, folder_pattern, providers) = row?;
        // A corrupt providers column must not turn into an allow: treat it as a block.
        let providers: Vec<String> = serde_json::from_str(&providers).unwrap_or_default();
        rules.push(PolicyRule {
            id,
            account_id,
            sender_pattern,
            folder_pattern,
            providers,
        });
    }
    Ok(rules)
}

/// Recomputes `ai_blocked` for every stored message of `account_id`.
pub(crate) fn refresh_ai_blocked(conn: &Connection, account_id: i64) -> Result<()> {
    let rules = load_rules(conn, Some(account_id))?;
    let pairs: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT folder, from_addr FROM mail_messages WHERE account_id = ?1",
        )?;
        stmt.query_map([account_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut update = conn.prepare(
        "UPDATE mail_messages SET ai_blocked = ?1
         WHERE account_id = ?2 AND folder = ?3 AND from_addr = ?4 AND ai_blocked <> ?1",
    )?;
    for (folder, from_addr) in pairs {
        let blocked = !evaluate_rules(&rules, &from_addr, &folder).is_allowed();
        update.execute(params![blocked, account_id, folder, from_addr])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::tests::sample;
    use crate::store::MailStore;

    fn rule(id: i64, sender: Option<&str>, folder: Option<&str>, providers: &[&str]) -> PolicyRule {
        PolicyRule {
            id,
            account_id: 1,
            sender_pattern: sender.map(str::to_owned),
            folder_pattern: folder.map(str::to_owned),
            providers: providers.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    fn setup() -> (PolicyStore, i64) {
        let db = Database::open_in_memory().expect("db");
        let store = MailStore::new(db.clone());
        let account = store.insert_account(&sample()).expect("account");
        (PolicyStore::new(db), account.id)
    }

    #[test]
    fn editing_a_rule_moves_its_scope_and_leaves_no_old_rule() {
        let (policy, account) = setup();
        let old = policy
            .upsert_rule(&NewRule::for_account(account, vec!["claude".to_owned()]))
            .unwrap();

        let edited = policy
            .replace_rule(
                old.id,
                &NewRule {
                    account_id: account,
                    sender_pattern: None,
                    folder_pattern: Some("INBOX".to_owned()),
                    providers: vec!["claude".to_owned()],
                },
            )
            .unwrap()
            .expect("rule exists");

        assert_eq!(edited.id, old.id, "edited in place");
        let rules = policy.list_rules(Some(account)).unwrap();
        assert_eq!(rules.len(), 1, "the account-wide rule is gone");
        assert_eq!(rules[0].folder_pattern.as_deref(), Some("INBOX"));
        assert!(
            !policy
                .evaluate(account, "a@x.org", "Secret")
                .unwrap()
                .is_allowed()
        );
        assert!(
            policy
                .evaluate(account, "a@x.org", "INBOX")
                .unwrap()
                .is_allowed()
        );
    }

    #[test]
    fn editing_into_an_occupied_scope_merges_and_removes_the_edited_rule() {
        let (policy, account) = setup();
        let wide = policy
            .upsert_rule(&NewRule::for_account(account, vec!["a".to_owned()]))
            .unwrap();
        let narrow = policy
            .upsert_rule(&NewRule {
                account_id: account,
                sender_pattern: Some("@x.org".to_owned()),
                folder_pattern: None,
                providers: vec!["b".to_owned()],
            })
            .unwrap();

        let result = policy
            .replace_rule(
                narrow.id,
                &NewRule::for_account(account, vec!["c".to_owned()]),
            )
            .unwrap()
            .expect("rule exists");

        assert_eq!(result.id, wide.id);
        let rules = policy.list_rules(Some(account)).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].providers, vec!["c"]);
    }

    #[test]
    fn replacing_a_missing_or_foreign_rule_changes_nothing() {
        let (policy, account) = setup();
        let rule = policy
            .upsert_rule(&NewRule::for_account(account, vec!["a".to_owned()]))
            .unwrap();
        let other = NewRule {
            account_id: account,
            sender_pattern: Some("@y.org".to_owned()),
            folder_pattern: None,
            providers: vec![],
        };
        assert!(policy.replace_rule(9999, &other).unwrap().is_none());
        assert_eq!(policy.list_rules(Some(account)).unwrap(), vec![rule]);
    }

    #[test]
    fn an_account_without_rules_is_denied() {
        let (policy, account) = setup();
        let decision = policy
            .evaluate(account, "anyone@example.com", "INBOX")
            .expect("evaluate");
        assert!(!decision.is_allowed());
        assert!(decision.allowed_providers.is_empty());
        assert!(decision.rule_ids.is_empty());
        // An unknown account is denied too, not an error.
        assert!(
            !policy
                .evaluate(9999, "a@b.c", "INBOX")
                .expect("evaluate")
                .is_allowed()
        );
    }

    #[test]
    fn an_account_wide_rule_allows_its_providers_only() {
        let (policy, account) = setup();
        policy
            .upsert_rule(&NewRule::for_account(account, vec!["local".to_owned()]))
            .expect("upsert");

        let decision = policy
            .evaluate(account, "x@example.com", "INBOX")
            .expect("evaluate");
        assert!(decision.is_allowed());
        assert!(decision.permits("local"));
        assert!(!decision.permits("cloud"));
    }

    #[test]
    fn rules_of_other_accounts_do_not_apply() {
        let db = Database::open_in_memory().expect("db");
        let store = MailStore::new(db.clone());
        let a = store.insert_account(&sample()).expect("a");
        let b = store
            .insert_account(&crate::AccountConfig {
                name: "other".to_owned(),
                ..sample()
            })
            .expect("b");
        let policy = PolicyStore::new(db);
        policy
            .upsert_rule(&NewRule::for_account(a.id, vec!["local".to_owned()]))
            .expect("upsert");

        assert!(
            policy
                .evaluate(a.id, "x@y.z", "INBOX")
                .unwrap()
                .is_allowed()
        );
        assert!(
            !policy
                .evaluate(b.id, "x@y.z", "INBOX")
                .unwrap()
                .is_allowed()
        );
    }

    #[test]
    fn sender_rule_takes_precedence_over_account_rule() {
        let rules = [
            rule(1, None, None, &["cloud", "local"]),
            rule(2, Some("boss@corp.com"), None, &["local"]),
        ];
        let boss = evaluate_rules(&rules, "Boss@Corp.com", "INBOX");
        assert_eq!(boss.allowed_providers, ["local"]);
        assert_eq!(boss.rule_ids, [2]);

        let other = evaluate_rules(&rules, "someone@else.com", "INBOX");
        assert_eq!(other.allowed_providers, ["cloud", "local"]);
    }

    #[test]
    fn a_sender_rule_with_no_providers_blocks_that_sender_only() {
        let rules = [
            rule(1, None, None, &["cloud"]),
            rule(2, Some("@hr.example.com"), None, &[]),
        ];
        assert!(!evaluate_rules(&rules, "anna@hr.example.com", "INBOX").is_allowed());
        assert!(evaluate_rules(&rules, "anna@example.com", "INBOX").is_allowed());
    }

    #[test]
    fn among_allow_rules_exact_address_beats_domain_beats_wildcard() {
        let rules = [
            rule(1, Some("*corp*"), None, &["a"]),
            rule(2, Some("@corp.com"), None, &["b"]),
            rule(3, Some("boss@corp.com"), None, &["c"]),
        ];
        assert_eq!(
            evaluate_rules(&rules, "boss@corp.com", "INBOX").allowed_providers,
            ["c"]
        );
        assert_eq!(
            evaluate_rules(&rules, "dev@corp.com", "INBOX").allowed_providers,
            ["b"]
        );
        assert_eq!(
            evaluate_rules(&rules, "dev@corp.org", "INBOX").allowed_providers,
            ["a"]
        );
    }

    #[test]
    fn sender_and_folder_rules_are_intersected() {
        let rules = [
            rule(1, None, Some("Work"), &["local"]),
            rule(2, Some("@example.com"), None, &["cloud"]),
        ];
        let decision = evaluate_rules(&rules, "x@example.com", "Work");
        assert!(!decision.is_allowed());
        assert_eq!(decision.rule_ids, [1, 2]);

        let rules = [
            rule(1, None, Some("Work"), &["local", "cloud"]),
            rule(2, Some("@example.com"), None, &["cloud"]),
        ];
        let decision = evaluate_rules(&rules, "x@example.com", "Work");
        assert_eq!(decision.allowed_providers, ["cloud"]);

        // Each rule alone still applies where the other does not match.
        assert_eq!(
            evaluate_rules(&rules, "x@example.com", "INBOX").allowed_providers,
            ["cloud"]
        );
        assert_eq!(
            evaluate_rules(&rules, "x@other.com", "Work").allowed_providers,
            ["cloud", "local"]
        );
    }

    #[test]
    fn a_broad_sender_allow_cannot_open_a_blocked_folder() {
        let rules = [
            rule(1, None, Some("Klinik"), &[]),
            rule(2, Some("@gmail.com"), None, &["claude_api"]),
        ];
        assert!(!evaluate_rules(&rules, "hasta@gmail.com", "Klinik").is_allowed());
        assert!(evaluate_rules(&rules, "hasta@gmail.com", "INBOX").is_allowed());
        // Even an exact-address allow does not cut through the folder block.
        let rules = [
            rule(1, None, Some("Klinik"), &[]),
            rule(2, Some("hasta@gmail.com"), None, &["claude_api"]),
        ];
        assert!(!evaluate_rules(&rules, "hasta@gmail.com", "Klinik").is_allowed());
    }

    #[test]
    fn a_blocking_sender_rule_wins_over_a_folder_allow() {
        let rules = [
            rule(1, None, Some("INBOX"), &["cloud"]),
            rule(2, Some("@hr.example.com"), None, &[]),
        ];
        assert!(!evaluate_rules(&rules, "a@hr.example.com", "INBOX").is_allowed());
        assert!(evaluate_rules(&rules, "a@example.com", "INBOX").is_allowed());
    }

    #[test]
    fn account_wide_rule_applies_only_without_a_narrower_match() {
        let rules = [
            rule(1, None, None, &["cloud"]),
            rule(2, None, Some("Private"), &[]),
        ];
        assert!(!evaluate_rules(&rules, "a@b.c", "Private").is_allowed());
        assert_eq!(
            evaluate_rules(&rules, "a@b.c", "INBOX").allowed_providers,
            ["cloud"]
        );
    }

    #[test]
    fn a_broader_explicit_block_beats_a_more_specific_allow() {
        // Sender axis: the exact-address allow does not carve out of the domain block.
        let rules = [
            rule(1, Some("@corp.com"), None, &[]),
            rule(2, Some("boss@corp.com"), None, &["claude_api"]),
        ];
        assert!(!evaluate_rules(&rules, "boss@corp.com", "INBOX").is_allowed());
        assert!(!evaluate_rules(&rules, "dev@corp.com", "INBOX").is_allowed());

        // A wildcard block beats an exact allow too.
        let rules = [
            rule(1, Some("*corp*"), None, &[]),
            rule(2, Some("boss@corp.com"), None, &["claude_api"]),
        ];
        assert!(!evaluate_rules(&rules, "boss@corp.com", "INBOX").is_allowed());

        // Folder axis: a literal-folder allow does not carve out of the glob block.
        let rules = [
            rule(1, None, Some("Klinik/*"), &[]),
            rule(2, None, Some("Klinik/Hasta"), &["claude_api"]),
        ];
        assert!(!evaluate_rules(&rules, "x@y.z", "Klinik/Hasta").is_allowed());
    }

    #[test]
    fn a_combined_allow_cannot_open_a_glob_folder_block() {
        let rules = [
            rule(1, None, Some("Klinik/*"), &[]),
            rule(
                2,
                Some("hasta@gmail.com"),
                Some("Klinik/Hasta"),
                &["claude_api"],
            ),
        ];
        let decision = evaluate_rules(&rules, "hasta@gmail.com", "Klinik/Hasta");
        assert!(!decision.is_allowed());
        assert_eq!(decision.rule_ids, [1, 2]);
    }

    #[test]
    fn a_block_does_not_leak_to_mail_it_does_not_match() {
        let rules = [
            rule(1, Some("@corp.com"), None, &[]),
            rule(2, Some("boss@corp.com"), None, &["claude_api"]),
            rule(3, None, None, &["local"]),
        ];
        // Not covered by any narrow rule: the account-wide fallback applies.
        assert_eq!(
            evaluate_rules(&rules, "x@other.com", "INBOX").allowed_providers,
            ["local"]
        );
    }

    #[test]
    fn an_account_wide_block_is_opened_by_a_narrower_allow() {
        // "Close the account, open one sender": the account-wide block is only the fallback.
        let rules = [
            rule(1, None, None, &[]),
            rule(2, Some("@ok.com"), None, &["cloud"]),
        ];
        let allowed = evaluate_rules(&rules, "a@ok.com", "INBOX");
        assert_eq!(allowed.allowed_providers, ["cloud"]);
        assert_eq!(allowed.rule_ids, [2]);
        assert!(!evaluate_rules(&rules, "a@other.com", "INBOX").is_allowed());

        // The same holds for a folder allow.
        let rules = [
            rule(1, None, None, &[]),
            rule(2, None, Some("Newsletters"), &["cloud"]),
        ];
        assert_eq!(
            evaluate_rules(&rules, "a@b.c", "Newsletters").allowed_providers,
            ["cloud"]
        );
        assert!(!evaluate_rules(&rules, "a@b.c", "INBOX").is_allowed());
    }

    #[test]
    fn a_combined_rule_cannot_open_a_folder_block() {
        let rules = [
            rule(1, None, Some("Klinik"), &[]),
            rule(2, Some("@gmail.com"), Some("Klinik"), &["claude_api"]),
        ];
        assert!(!evaluate_rules(&rules, "hasta@gmail.com", "Klinik").is_allowed());
        // A combined rule on its own narrows normally.
        let rules = [
            rule(1, None, None, &["cloud"]),
            rule(2, Some("@gmail.com"), Some("Klinik"), &[]),
        ];
        assert!(!evaluate_rules(&rules, "hasta@gmail.com", "Klinik").is_allowed());
        assert!(evaluate_rules(&rules, "hasta@gmail.com", "INBOX").is_allowed());
    }

    #[test]
    fn folder_rule_beats_account_rule_and_globs_work() {
        let rules = [
            rule(1, None, None, &["cloud"]),
            rule(2, None, Some("Private/*"), &[]),
        ];
        assert!(!evaluate_rules(&rules, "a@b.c", "Private/Health").is_allowed());
        assert!(evaluate_rules(&rules, "a@b.c", "INBOX").is_allowed());
        assert!(evaluate_rules(&rules, "a@b.c", "Privates").is_allowed());
    }

    #[test]
    fn rules_that_tie_are_intersected() {
        let rules = [
            rule(1, Some("@a.com"), None, &["x", "y"]),
            rule(2, Some("*@a.com"), None, &["y", "z"]),
        ];
        let decision = evaluate_rules(&rules, "u@a.com", "INBOX");
        assert_eq!(decision.allowed_providers, ["y"]);
        assert_eq!(decision.rule_ids, [1, 2]);
    }

    #[test]
    fn inbox_matches_case_insensitively_other_folders_do_not() {
        let rules = [
            rule(1, None, Some("INBOX"), &["p"]),
            rule(2, None, Some("Work"), &["q"]),
        ];
        assert!(evaluate_rules(&rules, "a@b.c", "Inbox").is_allowed());
        assert!(!evaluate_rules(&rules, "a@b.c", "work").is_allowed());
    }

    #[test]
    fn glob_matching_edge_cases() {
        assert!(glob_match("*", ""));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXbYY"));
        assert!(glob_match("*@example.com", "u@example.com"));
        assert!(!glob_match("*@example.com", "u@example.com.evil.org"));
        assert!(!glob_match("*@example.com", "u@notexample.com"));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "exactly"));
        // Pathological input stays fast.
        let text = "a".repeat(5000);
        assert!(!glob_match(&format!("{}b", "a*".repeat(200)), &text));
    }

    #[test]
    fn domain_pattern_does_not_match_lookalike_domains() {
        let rules = [rule(1, Some("@example.com"), None, &["p"])];
        assert!(evaluate_rules(&rules, "u@example.com", "INBOX").is_allowed());
        assert!(!evaluate_rules(&rules, "u@evilexample.com", "INBOX").is_allowed());
        assert!(!evaluate_rules(&rules, "u@example.com.evil.org", "INBOX").is_allowed());
    }

    #[test]
    fn rule_crud_round_trip() {
        let (policy, account) = setup();

        let created = policy
            .upsert_rule(&NewRule {
                account_id: account,
                sender_pattern: Some(" Boss@Corp.com ".to_owned()),
                folder_pattern: Some("inbox".to_owned()),
                providers: vec!["local".to_owned(), "cloud".to_owned(), "local".to_owned()],
            })
            .expect("create");
        assert_eq!(created.sender_pattern.as_deref(), Some("boss@corp.com"));
        assert_eq!(created.folder_pattern.as_deref(), Some("INBOX"));
        assert_eq!(created.providers, ["cloud", "local"]);

        let listed = policy.list_rules(Some(account)).expect("list");
        assert_eq!(listed, std::slice::from_ref(&created));
        assert_eq!(policy.list_rules(None).expect("list all"), listed);

        // Same scope replaces, it does not duplicate.
        let replaced = policy
            .upsert_rule(&NewRule {
                account_id: account,
                sender_pattern: Some("boss@corp.com".to_owned()),
                folder_pattern: Some("INBOX".to_owned()),
                providers: vec!["local".to_owned()],
            })
            .expect("replace");
        assert_eq!(replaced.id, created.id);
        let listed = policy.list_rules(Some(account)).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].providers, ["local"]);

        // A different scope is a second rule.
        policy
            .upsert_rule(&NewRule::for_account(account, vec!["cloud".to_owned()]))
            .expect("account-wide");
        assert_eq!(policy.list_rules(Some(account)).unwrap().len(), 2);

        assert!(policy.delete_rule(created.id).expect("delete"));
        assert!(!policy.delete_rule(created.id).expect("delete again"));
        let left = policy.list_rules(Some(account)).expect("list");
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].sender_pattern, None);
    }

    #[test]
    fn invalid_rules_are_rejected() {
        let (policy, account) = setup();
        let base = NewRule::for_account(account, vec!["local".to_owned()]);

        let bad_rules = [
            NewRule {
                providers: vec!["Not Valid".to_owned()],
                ..base.clone()
            },
            NewRule {
                providers: vec![String::new()],
                ..base.clone()
            },
            NewRule {
                sender_pattern: Some("  ".to_owned()),
                ..base.clone()
            },
            NewRule {
                sender_pattern: Some("a b@c.d".to_owned()),
                ..base.clone()
            },
            NewRule {
                folder_pattern: Some("x\r\ny".to_owned()),
                ..base.clone()
            },
        ];
        for bad in bad_rules {
            assert!(
                matches!(policy.upsert_rule(&bad), Err(Error::InvalidRule(_))),
                "{bad:?}"
            );
        }
        assert!(matches!(
            policy.upsert_rule(&NewRule::for_account(9999, vec![])),
            Err(Error::AccountNotFound(9999))
        ));
        assert!(policy.list_rules(Some(account)).unwrap().is_empty());
    }

    #[test]
    fn match_everything_patterns_collapse_to_none() {
        let (policy, account) = setup();
        let created = policy
            .upsert_rule(&NewRule {
                account_id: account,
                sender_pattern: Some("*".to_owned()),
                folder_pattern: Some("**".to_owned()),
                providers: vec!["p".to_owned()],
            })
            .expect("upsert");
        assert_eq!(created.sender_pattern, None);
        assert_eq!(created.folder_pattern, None);
    }

    #[test]
    fn corrupt_provider_column_is_treated_as_a_block() {
        let db = Database::open_in_memory().expect("db");
        let store = MailStore::new(db.clone());
        let account = store.insert_account(&sample()).expect("account");
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO mail_policy_rules (account_id, providers) VALUES (?1, 'not json')",
                [account.id],
            )?;
            Ok(())
        })
        .expect("insert");
        let policy = PolicyStore::new(db);
        assert!(
            !policy
                .evaluate(account.id, "a@b.c", "INBOX")
                .unwrap()
                .is_allowed()
        );
    }
}
