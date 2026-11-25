//! The interest profile and thumbs up/down feedback.
//!
//! The profile is free text the user writes ("distributed systems, Rust, security
//! advisories; not interested in celebrity news"). Feedback is one rating per item. Both feed
//! the scoring prompt: the profile verbatim, plus the most recent liked and disliked headlines
//! as examples.

use rusqlite::params;

use crate::parse::normalize_text;
use crate::store::Store;
use crate::{Error, Result};

/// Settings key holding the interest profile.
const PROFILE_KEY: &str = "feeds.interest_profile";

/// Longest profile accepted, in characters.
pub const MAX_PROFILE_CHARS: usize = 4000;

const MAX_EXAMPLE_CHARS: usize = 200;

/// A reader's verdict on an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rating {
    /// Thumbs up: more like this.
    Up,
    /// Thumbs down: less like this.
    Down,
}

impl Rating {
    /// The value stored in the database.
    pub fn value(self) -> i64 {
        match self {
            Rating::Up => 1,
            Rating::Down => -1,
        }
    }

    pub fn from_value(value: i64) -> Option<Self> {
        match value {
            1 => Some(Rating::Up),
            -1 => Some(Rating::Down),
            _ => None,
        }
    }
}

/// Recent headlines the reader rated, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedbackExamples {
    pub liked: Vec<String>,
    pub disliked: Vec<String>,
}

impl Store {
    /// The interest profile, or `None` when none is set.
    pub fn interest_profile(&self) -> Result<Option<String>> {
        let stored = self.db.get_setting(PROFILE_KEY)?;
        Ok(stored.filter(|text| !text.trim().is_empty()))
    }

    /// Replaces the interest profile. Blank text clears it. Line breaks are kept; control
    /// characters are removed.
    pub fn set_interest_profile(&self, text: &str) -> Result<()> {
        let cleaned: String = text
            .replace("\r\n", "\n")
            .chars()
            .filter(|ch| *ch == '\n' || *ch == '\t' || !ch.is_control())
            .collect();
        let cleaned = cleaned.trim();
        if cleaned.chars().count() > MAX_PROFILE_CHARS {
            return Err(Error::InvalidInput(format!(
                "the interest profile is longer than {MAX_PROFILE_CHARS} characters"
            )));
        }
        Ok(self.db.set_setting(PROFILE_KEY, cleaned)?)
    }

    /// Records the reader's rating of an item, replacing an earlier one.
    pub fn set_feedback(&self, item_id: i64, rating: Rating) -> Result<()> {
        let found = self.db.with_conn(|conn| {
            let Some(title) = Store::item_title(conn, item_id)? else {
                return Ok(false);
            };
            conn.execute(
                "INSERT INTO feed_feedback (item_id, title, rating) VALUES (?1, ?2, ?3)
                 ON CONFLICT (item_id) WHERE item_id IS NOT NULL DO UPDATE SET
                     rating = excluded.rating,
                     created_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
                params![item_id, title, rating.value()],
            )?;
            Ok(true)
        })?;
        if found {
            Ok(())
        } else {
            Err(Error::ItemNotFound(item_id))
        }
    }

    /// Withdraws the rating of an item. Withdrawing a rating that was never given is fine.
    pub fn clear_feedback(&self, item_id: i64) -> Result<()> {
        Ok(self.db.with_conn(|conn| {
            conn.execute("DELETE FROM feed_feedback WHERE item_id = ?1", [item_id])?;
            Ok(())
        })?)
    }

    /// The `limit` most recent liked and the `limit` most recent disliked headlines.
    pub fn feedback_examples(&self, limit: u32) -> Result<FeedbackExamples> {
        if limit == 0 {
            return Ok(FeedbackExamples::default());
        }
        Ok(self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT title FROM feed_feedback WHERE rating = ?1
                 ORDER BY created_at DESC, id DESC LIMIT ?2",
            )?;
            let mut examples = |rating: Rating| -> rusqlite::Result<Vec<String>> {
                statement
                    .query_map(params![rating.value(), limit], |row| {
                        row.get::<_, String>(0)
                    })?
                    .map(|title| title.map(|title| normalize_text(&title, MAX_EXAMPLE_CHARS)))
                    .collect()
            };
            Ok(FeedbackExamples {
                liked: examples(Rating::Up)?,
                disliked: examples(Rating::Down)?,
            })
        })?)
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use gleaner_core::Database;

    use super::*;
    use crate::store::{FetchMeta, NewItem};

    fn store_with_items(titles: &[&str]) -> (Store, Vec<i64>) {
        let store = Store::new(Database::open_in_memory().unwrap());
        let feed = store.add_feed("https://a.example/feed", None).unwrap().id;
        let items: Vec<NewItem> = titles
            .iter()
            .enumerate()
            .map(|(index, title)| NewItem {
                guid: index.to_string(),
                url: None,
                title: (*title).to_owned(),
                excerpt: String::new(),
                author: None,
                published_at: None,
            })
            .collect();
        let now: DateTime<Utc> = "2026-11-25T12:00:00Z".parse().unwrap();
        store
            .record_fetch_ok(feed, &FetchMeta::default(), &items, now)
            .unwrap();
        let ids = store
            .pending_items(3, now, 100)
            .unwrap()
            .into_iter()
            .rev()
            .map(|item| item.id)
            .collect();
        (store, ids)
    }

    #[test]
    fn the_profile_round_trips_and_blank_clears_it() {
        let (store, _) = store_with_items(&[]);
        assert_eq!(store.interest_profile().unwrap(), None);
        store
            .set_interest_profile("  Rust, databases\r\nNot: gossip\u{1b} ")
            .unwrap();
        assert_eq!(
            store.interest_profile().unwrap().as_deref(),
            Some("Rust, databases\nNot: gossip")
        );
        store.set_interest_profile("   ").unwrap();
        assert_eq!(store.interest_profile().unwrap(), None);
    }

    #[test]
    fn an_oversized_profile_is_refused() {
        let (store, _) = store_with_items(&[]);
        let text = "a".repeat(MAX_PROFILE_CHARS + 1);
        assert!(matches!(
            store.set_interest_profile(&text),
            Err(Error::InvalidInput(_))
        ));
        store
            .set_interest_profile(&"a".repeat(MAX_PROFILE_CHARS))
            .unwrap();
    }

    #[test]
    fn feedback_is_replaced_not_duplicated_and_can_be_withdrawn() {
        let (store, ids) = store_with_items(&["one"]);
        store.set_feedback(ids[0], Rating::Up).unwrap();
        store.set_feedback(ids[0], Rating::Down).unwrap();
        let examples = store.feedback_examples(10).unwrap();
        assert!(examples.liked.is_empty());
        assert_eq!(examples.disliked, ["one"]);

        store.clear_feedback(ids[0]).unwrap();
        store.clear_feedback(ids[0]).unwrap();
        assert_eq!(
            store.feedback_examples(10).unwrap(),
            FeedbackExamples::default()
        );
        assert!(matches!(
            store.set_feedback(9999, Rating::Up),
            Err(Error::ItemNotFound(9999))
        ));
    }

    #[test]
    fn examples_are_the_most_recent_up_to_the_limit() {
        let (store, ids) = store_with_items(&["a", "b", "c", "d"]);
        for id in &ids[..3] {
            store.set_feedback(*id, Rating::Up).unwrap();
        }
        store.set_feedback(ids[3], Rating::Down).unwrap();
        let examples = store.feedback_examples(2).unwrap();
        assert_eq!(examples.liked, ["c", "b"]);
        assert_eq!(examples.disliked, ["d"]);
        assert_eq!(
            store.feedback_examples(0).unwrap(),
            FeedbackExamples::default()
        );
    }

    #[test]
    fn feedback_outlives_its_feed() {
        let (store, ids) = store_with_items(&["kept"]);
        store.set_feedback(ids[0], Rating::Down).unwrap();
        store.remove_feed(1).unwrap();
        assert_eq!(store.feedback_examples(5).unwrap().disliked, ["kept"]);
    }
}
