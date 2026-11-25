//! Feeds, items and scores in SQLite.
//!
//! [`Store`] is synchronous, like [`Database`]. Async callers use [`Store::blocking`], which
//! runs a closure on the blocking thread pool. Every multi-row write is one transaction.

use chrono::{DateTime, SecondsFormat, Utc};
use gleaner_core::Database;
use reqwest::Url;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::fetch::validate_feed_url;
use crate::opml::OpmlFeed;
use crate::parse::normalize_text;
use crate::{Error, Result};

/// How many days back the brief and the scorer look, counted from an item's publication date
/// (or from when it was fetched, if the feed gave none). An archive imported today does not
/// put years-old posts in front of the reader.
pub const BRIEF_WINDOW_DAYS: i64 = 7;

const MAX_ERROR_CHARS: usize = 300;
const MAX_TITLE_CHARS: usize = 200;

/// Query parameters that only track where a click came from; they are not part of an item's
/// identity.
const TRACKING_PARAMS: &[&str] = &["fbclid", "gclid", "mc_cid", "mc_eid", "igshid"];

/// A subscribed feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feed {
    pub id: i64,
    pub url: String,
    pub title: Option<String>,
    pub site_url: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub last_fetched_at: Option<String>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub item_count: u32,
}

/// An entry ready to be stored. All text is already plain and single-line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewItem {
    /// Identity within the feed.
    pub guid: String,
    pub url: Option<String>,
    pub title: String,
    pub excerpt: String,
    pub author: Option<String>,
    /// RFC 3339, UTC.
    pub published_at: Option<String>,
}

/// What a successful fetch learned about the feed itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchMeta {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub title: Option<String>,
    pub site_url: Option<String>,
}

/// Result of subscribing to one URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddOutcome {
    pub id: i64,
    /// `false` when the feed was already subscribed.
    pub created: bool,
}

/// Result of an OPML import.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub added: usize,
    pub already_subscribed: usize,
}

/// A scored item as the brief shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BriefItem {
    pub id: i64,
    pub feed_id: i64,
    pub feed_title: Option<String>,
    pub title: String,
    pub url: Option<String>,
    pub published_at: Option<String>,
    pub score: u8,
    /// One-sentence justification written by the AI.
    pub reason: String,
    /// Short summary written by the AI.
    pub summary: String,
    pub rating: Option<crate::profile::Rating>,
}

/// An item waiting for a score.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingItem {
    pub id: i64,
    pub feed_title: Option<String>,
    pub title: String,
    pub excerpt: String,
}

/// A score to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoreUpdate {
    pub item_id: i64,
    pub score: u8,
    pub reason: String,
    pub summary: String,
}

/// Row counts, for status output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub feeds: u32,
    pub items: u32,
    pub scored: u32,
    pub unscored: u32,
}

/// Access to the RSS tables. Cheap to clone.
#[derive(Clone)]
pub struct Store {
    pub(crate) db: Database,
}

impl Store {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Runs `work` on the blocking thread pool.
    pub async fn blocking<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> Result<T> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || work(&store))
            .await
            .map_err(|error| Error::Task(error.to_string()))?
    }

    // -- feeds ------------------------------------------------------------------------------

    /// Subscribes to `url`. Subscribing twice is not an error; the existing feed is returned.
    pub fn add_feed(&self, url: &str, title: Option<&str>) -> Result<AddOutcome> {
        let url = validate_feed_url(url)?;
        let title = title
            .map(|title| normalize_text(title, MAX_TITLE_CHARS))
            .filter(|title| !title.is_empty());
        Ok(self
            .db
            .with_conn(|conn| insert_feed(conn, &url, title.as_deref()))?)
    }

    /// Subscribes to every feed of an OPML import in one transaction.
    pub fn import_feeds(&self, feeds: &[OpmlFeed]) -> Result<ImportReport> {
        Ok(self.db.with_conn(|conn| {
            let tx = conn.transaction()?;
            let mut report = ImportReport::default();
            for feed in feeds {
                if insert_feed(&tx, &feed.url, feed.title.as_deref())?.created {
                    report.added += 1;
                } else {
                    report.already_subscribed += 1;
                }
            }
            tx.commit()?;
            Ok(report)
        })?)
    }

    /// Unsubscribes. Its items go with it; feedback already given is kept.
    pub fn remove_feed(&self, id: i64) -> Result<()> {
        let removed = self
            .db
            .with_conn(|conn| Ok(conn.execute("DELETE FROM feeds WHERE id = ?1", [id])?))?;
        if removed == 0 {
            return Err(Error::FeedNotFound(id));
        }
        Ok(())
    }

    /// Every feed, in the order they were added.
    pub fn list_feeds(&self) -> Result<Vec<Feed>> {
        Ok(self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT f.id, f.url, f.title, f.site_url, f.etag, f.last_modified,
                        f.last_fetched_at, f.last_error, f.consecutive_failures,
                        (SELECT COUNT(*) FROM feed_items i WHERE i.feed_id = f.id)
                 FROM feeds f ORDER BY f.id",
            )?;
            let feeds = statement
                .query_map([], feed_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(feeds)
        })?)
    }

    /// Records a successful fetch: stores the validators and the feed's own metadata, then the
    /// items. Returns how many items were new. Failure counters are reset.
    pub fn record_fetch_ok(
        &self,
        feed_id: i64,
        meta: &FetchMeta,
        items: &[NewItem],
        now: DateTime<Utc>,
    ) -> Result<usize> {
        let fetched_at = timestamp(now);
        Ok(self.db.with_conn(|conn| {
            let tx = conn.transaction()?;
            let updated = tx.execute(
                "UPDATE feeds SET
                     etag = ?2, last_modified = ?3,
                     title = COALESCE(?4, title), site_url = COALESCE(?5, site_url),
                     last_fetched_at = ?6, last_error = NULL, consecutive_failures = 0
                 WHERE id = ?1",
                params![
                    feed_id,
                    meta.etag,
                    meta.last_modified,
                    meta.title,
                    meta.site_url,
                    fetched_at
                ],
            )?;
            if updated == 0 {
                // The feed was removed while it was being fetched; drop the result.
                return Ok(0);
            }
            let mut inserted = 0;
            {
                let mut insert = tx.prepare(
                    "INSERT OR IGNORE INTO feed_items
                         (feed_id, guid, url, url_key, title, excerpt, author, published_at,
                          fetched_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?;
                for item in items {
                    let url_key = item.url.as_deref().and_then(url_key);
                    inserted += insert.execute(params![
                        feed_id,
                        item.guid,
                        item.url,
                        url_key,
                        item.title,
                        item.excerpt,
                        item.author,
                        item.published_at,
                        fetched_at
                    ])?;
                }
            }
            tx.commit()?;
            Ok(inserted)
        })?)
    }

    /// Records a `304 Not Modified` answer.
    pub fn record_not_modified(&self, feed_id: i64, now: DateTime<Utc>) -> Result<()> {
        Ok(self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE feeds SET last_fetched_at = ?2, last_error = NULL, consecutive_failures = 0
                 WHERE id = ?1",
                params![feed_id, timestamp(now)],
            )?;
            Ok(())
        })?)
    }

    /// Records a failed fetch. The validators are kept so the next attempt stays conditional.
    pub fn record_fetch_error(
        &self,
        feed_id: i64,
        message: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let message = normalize_text(message, MAX_ERROR_CHARS);
        Ok(self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE feeds SET last_fetched_at = ?2, last_error = ?3,
                                  consecutive_failures = consecutive_failures + 1
                 WHERE id = ?1",
                params![feed_id, timestamp(now), message],
            )?;
            Ok(())
        })?)
    }

    // -- scoring ----------------------------------------------------------------------------

    /// Items without a score that have been tried fewer than `max_attempts` times, newest
    /// first, published (or, without a date, fetched) at or after `since`.
    pub fn pending_items(
        &self,
        max_attempts: u32,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<PendingItem>> {
        Ok(self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT i.id, f.title, i.title, i.excerpt
                 FROM feed_items i JOIN feeds f ON f.id = i.feed_id
                 WHERE i.score IS NULL AND i.score_attempts < ?1
                   AND COALESCE(i.published_at, i.fetched_at) >= ?2
                 ORDER BY COALESCE(i.published_at, i.fetched_at) DESC, i.id DESC
                 LIMIT ?3",
            )?;
            let items = statement
                .query_map(
                    params![max_attempts, timestamp(since), limit as i64],
                    |row| {
                        Ok(PendingItem {
                            id: row.get(0)?,
                            feed_title: row.get(1)?,
                            title: row.get(2)?,
                            excerpt: row.get(3)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(items)
        })?)
    }

    /// Stores `updates` and counts one more scoring attempt for every scored item and every id in
    /// `unanswered`.
    pub fn apply_scores(
        &self,
        updates: &[ScoreUpdate],
        unanswered: &[i64],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let scored_at = timestamp(now);
        Ok(self.db.with_conn(|conn| {
            let tx = conn.transaction()?;
            {
                let mut score = tx.prepare(
                    "UPDATE feed_items SET score = ?2, score_reason = ?3, score_summary = ?4,
                                           scored_at = ?5, score_attempts = score_attempts + 1
                     WHERE id = ?1",
                )?;
                for update in updates {
                    score.execute(params![
                        update.item_id,
                        update.score,
                        update.reason,
                        update.summary,
                        scored_at
                    ])?;
                }
                let mut miss = tx.prepare(
                    "UPDATE feed_items SET score_attempts = score_attempts + 1 WHERE id = ?1",
                )?;
                for id in unanswered {
                    miss.execute([id])?;
                }
            }
            tx.commit()?;
            Ok(())
        })?)
    }

    /// Items scored at or above `min_score` and published (or fetched) at or after `since`, best first, at
    /// most `limit`.
    pub fn brief_items(
        &self,
        min_score: u8,
        limit: u32,
        since: DateTime<Utc>,
    ) -> Result<Vec<BriefItem>> {
        Ok(self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT i.id, i.feed_id, f.title, i.title, i.url, i.published_at, i.score,
                        i.score_reason, i.score_summary, fb.rating
                 FROM feed_items i
                 JOIN feeds f ON f.id = i.feed_id
                 LEFT JOIN feed_feedback fb ON fb.item_id = i.id
                 WHERE i.score >= ?1 AND COALESCE(i.published_at, i.fetched_at) >= ?2
                 ORDER BY i.score DESC, COALESCE(i.published_at, i.fetched_at) DESC, i.id DESC
                 LIMIT ?3",
            )?;
            let items = statement
                .query_map(params![min_score, timestamp(since), limit], |row| {
                    Ok(BriefItem {
                        id: row.get(0)?,
                        feed_id: row.get(1)?,
                        feed_title: row.get(2)?,
                        title: row.get(3)?,
                        url: row.get(4)?,
                        published_at: row.get(5)?,
                        score: row.get(6)?,
                        reason: row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                        summary: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        rating: row
                            .get::<_, Option<i64>>(9)?
                            .and_then(crate::profile::Rating::from_value),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(items)
        })?)
    }

    /// Row counts.
    pub fn counts(&self) -> Result<Counts> {
        Ok(self.db.with_conn(|conn| {
            let count =
                |sql: &str| -> rusqlite::Result<u32> { conn.query_row(sql, [], |r| r.get(0)) };
            Ok(Counts {
                feeds: count("SELECT COUNT(*) FROM feeds")?,
                items: count("SELECT COUNT(*) FROM feed_items")?,
                scored: count("SELECT COUNT(*) FROM feed_items WHERE score IS NOT NULL")?,
                unscored: count("SELECT COUNT(*) FROM feed_items WHERE score IS NULL")?,
            })
        })?)
    }

    /// The title of an item, if it exists.
    pub(crate) fn item_title(conn: &Connection, item_id: i64) -> rusqlite::Result<Option<String>> {
        conn.query_row(
            "SELECT title FROM feed_items WHERE id = ?1",
            [item_id],
            |row| row.get(0),
        )
        .optional()
    }
}

fn insert_feed(
    conn: &Connection,
    url: &str,
    title: Option<&str>,
) -> gleaner_core::Result<AddOutcome> {
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO feeds (url, title) VALUES (?1, ?2)",
        params![url, title],
    )?;
    let id: i64 = conn.query_row("SELECT id FROM feeds WHERE url = ?1", [url], |row| {
        row.get(0)
    })?;
    Ok(AddOutcome {
        id,
        created: inserted == 1,
    })
}

fn feed_from_row(row: &Row<'_>) -> rusqlite::Result<Feed> {
    Ok(Feed {
        id: row.get(0)?,
        url: row.get(1)?,
        title: row.get(2)?,
        site_url: row.get(3)?,
        etag: row.get(4)?,
        last_modified: row.get(5)?,
        last_fetched_at: row.get(6)?,
        last_error: row.get(7)?,
        consecutive_failures: row.get(8)?,
        item_count: row.get(9)?,
    })
}

/// RFC 3339 in UTC with second precision; such strings sort like the times they name.
pub(crate) fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The identity of an item's link: no fragment, no tracking parameters.
pub fn url_key(raw: &str) -> Option<String> {
    let mut url = Url::parse(raw).ok()?;
    url.set_fragment(None);
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| !name.starts_with("utm_") && !TRACKING_PARAMS.contains(&name.as_ref()))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::new(Database::open_in_memory().unwrap())
    }

    fn now() -> DateTime<Utc> {
        "2026-11-25T12:00:00Z".parse().unwrap()
    }

    fn item(guid: &str, url: Option<&str>, title: &str) -> NewItem {
        NewItem {
            guid: guid.to_owned(),
            url: url.map(str::to_owned),
            title: title.to_owned(),
            excerpt: String::new(),
            author: None,
            published_at: None,
        }
    }

    #[test]
    fn url_key_drops_fragments_and_tracking_parameters_only() {
        assert_eq!(
            url_key("https://a.example/p?id=7&utm_source=x&fbclid=1#top").as_deref(),
            Some("https://a.example/p?id=7")
        );
        assert_eq!(
            url_key("https://a.example/p?utm_medium=y").as_deref(),
            Some("https://a.example/p")
        );
        assert_eq!(url_key("not a url"), None);
    }

    #[test]
    fn feeds_are_unique_by_url_and_listed_in_order() {
        let store = store();
        let first = store.add_feed("https://a.example/feed", Some("A")).unwrap();
        let again = store.add_feed("https://a.example/feed#x", None).unwrap();
        let second = store.add_feed("https://b.example/feed", None).unwrap();
        assert!(first.created && !again.created && second.created);
        assert_eq!(first.id, again.id);
        let feeds = store.list_feeds().unwrap();
        assert_eq!(feeds.len(), 2);
        assert_eq!(feeds[0].title.as_deref(), Some("A"));
        assert!(store.add_feed("ftp://a.example/feed", None).is_err());
    }

    #[test]
    fn import_counts_new_and_existing_feeds() {
        let store = store();
        store.add_feed("https://a.example/feed", None).unwrap();
        let report = store
            .import_feeds(&[
                OpmlFeed {
                    url: "https://a.example/feed".into(),
                    title: None,
                },
                OpmlFeed {
                    url: "https://b.example/feed".into(),
                    title: Some("B".into()),
                },
            ])
            .unwrap();
        assert_eq!(
            report,
            ImportReport {
                added: 1,
                already_subscribed: 1
            }
        );
    }

    #[test]
    fn items_are_deduplicated_by_guid_and_by_url_across_feeds() {
        let store = store();
        let a = store.add_feed("https://a.example/feed", None).unwrap().id;
        let b = store.add_feed("https://b.example/feed", None).unwrap().id;
        let meta = FetchMeta::default();

        let first = [
            item("g1", Some("https://news.example/1"), "One"),
            item("g1", Some("https://news.example/other"), "Same guid"),
            item("g2", None, "No url"),
        ];
        assert_eq!(store.record_fetch_ok(a, &meta, &first, now()).unwrap(), 2);
        // Same guid again: nothing new.
        assert_eq!(store.record_fetch_ok(a, &meta, &first, now()).unwrap(), 0);
        // Another feed carries the same article under another guid and a tracking suffix.
        let syndicated = [item(
            "x9",
            Some("https://news.example/1?utm_source=feed#c"),
            "One",
        )];
        assert_eq!(
            store.record_fetch_ok(b, &meta, &syndicated, now()).unwrap(),
            0
        );
        // Items without a URL never collide on it.
        let more = [item("g3", None, "No url either")];
        assert_eq!(store.record_fetch_ok(b, &meta, &more, now()).unwrap(), 1);
        assert_eq!(store.counts().unwrap().items, 3);
    }

    #[test]
    fn fetch_results_update_the_feed_row() {
        let store = store();
        let id = store.add_feed("https://a.example/feed", None).unwrap().id;
        let meta = FetchMeta {
            etag: Some("\"v1\"".into()),
            last_modified: Some("Tue, 24 Nov 2026 08:00:00 GMT".into()),
            title: Some("Feed A".into()),
            site_url: Some("https://a.example/".into()),
        };
        store.record_fetch_ok(id, &meta, &[], now()).unwrap();
        let feed = &store.list_feeds().unwrap()[0];
        assert_eq!(feed.etag.as_deref(), Some("\"v1\""));
        assert_eq!(feed.title.as_deref(), Some("Feed A"));
        assert_eq!(
            feed.last_fetched_at.as_deref(),
            Some("2026-11-25T12:00:00Z")
        );

        store
            .record_fetch_error(id, "boom\nline two", now())
            .unwrap();
        store.record_fetch_error(id, "boom again", now()).unwrap();
        let feed = &store.list_feeds().unwrap()[0];
        assert_eq!(feed.consecutive_failures, 2);
        assert_eq!(feed.last_error.as_deref(), Some("boom again"));
        // The validators survive a failure.
        assert_eq!(feed.etag.as_deref(), Some("\"v1\""));

        store.record_not_modified(id, now()).unwrap();
        let feed = &store.list_feeds().unwrap()[0];
        assert_eq!(
            (feed.consecutive_failures, feed.last_error.as_deref()),
            (0, None)
        );
    }

    #[test]
    fn a_fetch_result_for_a_removed_feed_is_dropped() {
        let store = store();
        let id = store.add_feed("https://a.example/feed", None).unwrap().id;
        store.remove_feed(id).unwrap();
        let stored = store
            .record_fetch_ok(id, &FetchMeta::default(), &[item("g", None, "t")], now())
            .unwrap();
        assert_eq!(stored, 0);
        assert!(matches!(store.remove_feed(id), Err(Error::FeedNotFound(_))));
    }

    #[test]
    fn removing_a_feed_removes_its_items() {
        let store = store();
        let id = store.add_feed("https://a.example/feed", None).unwrap().id;
        store
            .record_fetch_ok(id, &FetchMeta::default(), &[item("g", None, "t")], now())
            .unwrap();
        store.remove_feed(id).unwrap();
        assert_eq!(store.counts().unwrap(), Counts::default());
    }

    #[test]
    fn pending_items_respect_attempts_window_and_limit() {
        let store = store();
        let id = store.add_feed("https://a.example/feed", None).unwrap().id;
        let items = [
            item("1", None, "one"),
            item("2", None, "two"),
            item("3", None, "three"),
        ];
        store
            .record_fetch_ok(id, &FetchMeta::default(), &items, now())
            .unwrap();

        let all = store
            .pending_items(3, now() - chrono::Duration::days(1), 10)
            .unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(store.pending_items(3, now(), 2).unwrap().len(), 2);
        assert!(
            store
                .pending_items(3, now() + chrono::Duration::days(1), 10)
                .unwrap()
                .is_empty()
        );

        // Three failed attempts take an item out of rotation.
        for _ in 0..3 {
            store.apply_scores(&[], &[all[0].id], now()).unwrap();
        }
        let left = store.pending_items(3, now(), 10).unwrap();
        assert_eq!(left.len(), 2);
        assert!(left.iter().all(|pending| pending.id != all[0].id));
    }

    #[test]
    fn old_archive_entries_fall_outside_the_window() {
        let store = store();
        let id = store.add_feed("https://a.example/feed", None).unwrap().id;
        let mut archive = item("old", None, "From 2019");
        archive.published_at = Some("2019-03-01T00:00:00Z".to_owned());
        let mut fresh = item("new", None, "Yesterday");
        fresh.published_at = Some("2026-11-24T09:00:00Z".to_owned());
        let undated = item("none", None, "No date");
        store
            .record_fetch_ok(id, &FetchMeta::default(), &[archive, fresh, undated], now())
            .unwrap();

        let since = now() - chrono::Duration::days(BRIEF_WINDOW_DAYS);
        let pending = store.pending_items(3, since, 10).unwrap();
        let titles: Vec<_> = pending.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["No date", "Yesterday"]);

        // The brief applies the same window, even for an item scored before.
        let update = |item_id| ScoreUpdate {
            item_id,
            score: 95,
            reason: String::new(),
            summary: String::new(),
        };
        let all = store
            .pending_items(3, "2000-01-01T00:00:00Z".parse().unwrap(), 10)
            .unwrap();
        let updates: Vec<_> = all.iter().map(|p| update(p.id)).collect();
        store.apply_scores(&updates, &[], now()).unwrap();
        let brief = store.brief_items(0, 10, since).unwrap();
        assert_eq!(brief.len(), 2);
        assert!(brief.iter().all(|item| item.title != "From 2019"));
    }

    #[test]
    fn brief_items_filter_by_threshold_and_order_by_score() {
        let store = store();
        let id = store
            .add_feed("https://a.example/feed", Some("Feed A"))
            .unwrap()
            .id;
        let items = [
            item("1", None, "low"),
            item("2", None, "high"),
            item("3", None, "mid"),
        ];
        store
            .record_fetch_ok(id, &FetchMeta::default(), &items, now())
            .unwrap();
        let pending = store.pending_items(3, now(), 10).unwrap();
        let id_of = |title: &str| pending.iter().find(|p| p.title == title).unwrap().id;
        let update = |title: &str, score: u8| ScoreUpdate {
            item_id: id_of(title),
            score,
            reason: format!("why {title}"),
            summary: String::new(),
        };
        store
            .apply_scores(
                &[update("low", 20), update("high", 95), update("mid", 70)],
                &[],
                now(),
            )
            .unwrap();

        let brief = store.brief_items(70, 10, now()).unwrap();
        let titles: Vec<_> = brief.iter().map(|item| item.title.as_str()).collect();
        assert_eq!(titles, ["high", "mid"]);
        assert_eq!(brief[0].reason, "why high");
        assert_eq!(brief[0].feed_title.as_deref(), Some("Feed A"));
        assert_eq!(store.brief_items(70, 1, now()).unwrap().len(), 1);
        assert_eq!(store.brief_items(0, 10, now()).unwrap().len(), 3);
        // Scored items are no longer pending.
        assert!(store.pending_items(3, now(), 10).unwrap().is_empty());
    }
}
