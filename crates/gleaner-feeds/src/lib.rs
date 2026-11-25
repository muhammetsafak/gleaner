//! Gleaner RSS pipeline: OPML import, conditional fetch, parsing, deduplication, AI scoring and
//! the interest profile.
//!
//! The moving parts:
//!
//! - [`opml`] reads a subscription list; [`store::Store`] keeps feeds, items and feedback in
//!   SQLite.
//! - [`fetch::Fetcher`] does conditional GETs (`ETag` / `Last-Modified`) and [`parse`] turns a
//!   document into plain-text items.
//! - [`score`] asks the `feed_score` AI task to rate headlines in batches; [`profile`] holds the
//!   interest profile and the thumbs up/down feedback that is fed back into the next prompt.
//! - [`Pipeline::run_cycle`] ties the steps together; the scheduler calls it.
//!
//! Feed content is untrusted. It is flattened to plain text before it is stored, it only ever
//! reaches the AI as quoted data, and AI output is stored and displayed, never acted on.

pub mod fetch;
pub mod opml;
pub mod parse;
pub mod profile;
pub mod score;
pub mod store;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use gleaner_ai::{AiError, Registry};
use gleaner_core::Database;
use gleaner_core::config::FeedsConfig;

pub use fetch::{Conditional, Fetched, Fetcher};
pub use opml::OpmlFeed;
pub use profile::{FeedbackExamples, Rating};
pub use score::ScoreReport;
pub use store::{AddOutcome, BriefItem, Counts, Feed, ImportReport, NewItem, Store};

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong in the RSS pipeline.
///
/// Messages never contain feed credentials, prompts or model output.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Core(#[from] gleaner_core::Error),
    #[error("invalid feed URL: {0}")]
    InvalidUrl(String),
    #[error("invalid OPML: {0}")]
    Opml(String),
    #[error("fetch failed: {0}")]
    Fetch(String),
    #[error("cannot parse the feed: {0}")]
    Parse(String),
    #[error("feed {0} does not exist")]
    FeedNotFound(i64),
    #[error("item {0} does not exist")]
    ItemNotFound(i64),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("AI error: {0}")]
    Ai(#[from] AiError),
    #[error("background task failed: {0}")]
    Task(String),
}

/// How many feeds are fetched at the same time.
const FETCH_CONCURRENCY: usize = 4;

/// Outcome of fetching one feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedOutcome {
    /// The server answered 304; nothing changed.
    NotModified,
    /// The document was fetched; `new_items` were not seen before.
    Updated { new_items: usize },
    /// Fetching or parsing failed; the message is stored on the feed.
    Failed(String),
}

/// Summary of one fetch pass over all feeds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchReport {
    pub feeds: usize,
    pub updated: usize,
    pub not_modified: usize,
    pub failed: usize,
    pub new_items: usize,
    /// `(feed id, message)` for every failed feed.
    pub errors: Vec<(i64, String)>,
}

/// Summary of one full cycle: fetch, then score.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CycleReport {
    pub fetch: FetchReport,
    pub score: ScoreReport,
}

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The RSS pipeline: fetch, parse, deduplicate, score.
pub struct Pipeline {
    store: Store,
    fetcher: Fetcher,
    registry: Arc<Registry>,
    config: FeedsConfig,
    /// Serializes cycles within this process, so two callers of one `Pipeline` never score the
    /// same items twice. Separate processes (`gleaner feeds fetch` while `gleaner serve` runs)
    /// are not coordinated.
    cycle_lock: tokio::sync::Mutex<()>,
    clock: Clock,
}

impl Pipeline {
    /// Builds the pipeline with the default HTTP client.
    pub fn new(db: Database, registry: Arc<Registry>, config: FeedsConfig) -> Result<Self> {
        Ok(Self::with_fetcher(db, registry, config, Fetcher::new()?))
    }

    /// Builds the pipeline with a custom [`Fetcher`] (tests).
    pub fn with_fetcher(
        db: Database,
        registry: Arc<Registry>,
        config: FeedsConfig,
        fetcher: Fetcher,
    ) -> Self {
        Self {
            store: Store::new(db),
            fetcher,
            registry,
            config,
            cycle_lock: tokio::sync::Mutex::new(()),
            clock: Arc::new(Utc::now),
        }
    }

    /// Replaces the clock the pipeline reads the time from (tests pin it so fixtures with fixed
    /// dates stay inside the scoring and brief window).
    pub fn with_clock(mut self, clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn config(&self) -> &FeedsConfig {
        &self.config
    }

    /// Fetches every subscribed feed and stores the new items.
    pub async fn fetch_all(&self) -> Result<FetchReport> {
        let feeds = self.store.blocking(|store| store.list_feeds()).await?;
        let mut report = FetchReport {
            feeds: feeds.len(),
            ..FetchReport::default()
        };
        let mut outcomes = futures::stream::iter(feeds)
            .map(|feed| async move {
                let outcome = self.fetch_feed(&feed).await;
                (feed.id, outcome)
            })
            .buffer_unordered(FETCH_CONCURRENCY);
        while let Some((id, outcome)) = outcomes.next().await {
            match outcome {
                FeedOutcome::NotModified => report.not_modified += 1,
                FeedOutcome::Updated { new_items } => {
                    report.updated += 1;
                    report.new_items += new_items;
                }
                FeedOutcome::Failed(message) => {
                    report.failed += 1;
                    report.errors.push((id, message));
                }
            }
        }
        report.errors.sort();
        Ok(report)
    }

    /// Fetches one feed and records the result, including a failure, on the feed row.
    pub async fn fetch_feed(&self, feed: &Feed) -> FeedOutcome {
        let now = self.now();
        let id = feed.id;
        match self.try_fetch_feed(feed, now).await {
            Ok(outcome) => outcome,
            Err(error) => {
                let message = error.to_string();
                tracing::warn!(feed = id, "feed fetch failed: {message}");
                let stored = message.clone();
                if let Err(db_error) = self
                    .store
                    .blocking(move |store| store.record_fetch_error(id, &stored, now))
                    .await
                {
                    tracing::warn!(feed = id, "cannot record the fetch error: {db_error}");
                }
                FeedOutcome::Failed(message)
            }
        }
    }

    async fn try_fetch_feed(&self, feed: &Feed, now: DateTime<Utc>) -> Result<FeedOutcome> {
        let id = feed.id;
        let condition = Conditional {
            etag: feed.etag.clone(),
            last_modified: feed.last_modified.clone(),
        };
        match self.fetcher.fetch(&feed.url, &condition).await? {
            Fetched::NotModified => {
                self.store
                    .blocking(move |store| store.record_not_modified(id, now))
                    .await?;
                Ok(FeedOutcome::NotModified)
            }
            Fetched::Modified {
                body,
                etag,
                last_modified,
            } => {
                let url = feed.url.clone();
                let parsed =
                    tokio::task::spawn_blocking(move || parse::parse_feed_at(&body, &url, now))
                        .await
                        .map_err(|error| Error::Task(error.to_string()))??;
                let new_items = self
                    .store
                    .blocking(move |store| {
                        store.record_fetch_ok(
                            id,
                            &store::FetchMeta {
                                etag,
                                last_modified,
                                title: parsed.title,
                                site_url: parsed.site_url,
                            },
                            &parsed.items,
                            now,
                        )
                    })
                    .await?;
                Ok(FeedOutcome::Updated { new_items })
            }
        }
    }

    /// Scores items that have no score yet. A provider problem does not fail the call; it is
    /// reported in [`ScoreReport::aborted`].
    pub async fn score_pending(&self) -> Result<ScoreReport> {
        score::score_pending(&self.store, &self.registry, &self.config, self.now()).await
    }

    /// One scheduler tick: fetch every feed, then score what is new.
    pub async fn run_cycle(&self) -> Result<CycleReport> {
        let _guard = self.cycle_lock.lock().await;
        let fetch = self.fetch_all().await?;
        let score = self.score_pending().await?;
        tracing::info!(
            feeds = fetch.feeds,
            new_items = fetch.new_items,
            failed = fetch.failed,
            scored = score.scored,
            "feed cycle finished"
        );
        Ok(CycleReport { fetch, score })
    }

    /// The items the brief shows right now: scored at or above the configured threshold, at
    /// most `max_brief_items`, best first.
    pub async fn brief(&self) -> Result<Vec<BriefItem>> {
        let threshold = self.config.score_threshold;
        let limit = self.config.max_brief_items;
        let since = self.now() - chrono::Duration::days(store::BRIEF_WINDOW_DAYS);
        self.store
            .blocking(move |store| store.brief_items(threshold, limit, since))
            .await
    }
}
