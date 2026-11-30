//! `gleaner feeds ...`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use clap::{Args, Subcommand};
use gleaner_ai::Registry;
use gleaner_core::{AppPaths, Config, Database, Secrets};
use gleaner_feeds::fetch::display_url;
use gleaner_feeds::opml::{MAX_OPML_BYTES, parse_opml};
use gleaner_feeds::{CycleReport, Feed, Pipeline, Store};

#[derive(Debug, Args)]
pub struct FeedsArgs {
    #[command(subcommand)]
    pub command: FeedsCommand,
}

#[derive(Debug, Subcommand)]
pub enum FeedsCommand {
    /// Import feeds from an OPML file.
    Import {
        /// Path of the OPML file.
        path: PathBuf,
    },
    /// List subscribed feeds.
    List,
    /// Subscribe to a feed.
    Add {
        /// Feed URL.
        url: String,
    },
    /// Unsubscribe from a feed.
    Remove {
        /// Feed ID as shown by `feeds list`.
        id: i64,
    },
    /// Fetch all feeds now and score the new items.
    Fetch,
}

/// Loads the config and opens (creating if needed) the database.
pub(crate) fn open_runtime(paths: &AppPaths) -> anyhow::Result<(Config, Database)> {
    paths.ensure_dirs()?;
    let config = Config::load(&paths.config_file())?;
    let database = Database::open(&paths.database_file())?;
    Ok((config, database))
}

pub async fn run(paths: &AppPaths, args: FeedsArgs) -> anyhow::Result<()> {
    let (config, database) = open_runtime(paths)?;
    let store = Store::new(database.clone());
    match args.command {
        FeedsCommand::Import { path } => println!("{}", import(&store, &path)?),
        FeedsCommand::List => print!("{}", render_feed_list(&store.list_feeds()?)),
        FeedsCommand::Add { url } => {
            let outcome = store.add_feed(&url, None)?;
            if outcome.created {
                println!("Added feed {}.", outcome.id);
            } else {
                println!("Already subscribed (feed {}).", outcome.id);
            }
        }
        FeedsCommand::Remove { id } => {
            store.remove_feed(id)?;
            println!("Removed feed {id}.");
        }
        FeedsCommand::Fetch => {
            let registry = Registry::from_config(&config.ai, &Secrets::keyring())?;
            let pipeline = Pipeline::new(database, Arc::new(registry), config.feeds)?;
            let report = pipeline.run_cycle().await?;
            print!("{}", render_cycle(&report));
            if let Some(reason) = &report.score.aborted {
                eprintln!("warning: scoring did not run: {reason}");
            }
        }
    }
    Ok(())
}

/// Reads an OPML file and subscribes to its feeds.
fn import(store: &Store, path: &Path) -> anyhow::Result<String> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .len();
    if size > MAX_OPML_BYTES as u64 {
        bail!(
            "{} is larger than {} MiB",
            path.display(),
            MAX_OPML_BYTES / (1024 * 1024)
        );
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read {} as UTF-8 text", path.display()))?;
    let import = parse_opml(&text)?;
    let report = store.import_feeds(&import.feeds)?;
    let mut message = format!(
        "Imported {} new feed(s); {} already subscribed",
        report.added, report.already_subscribed
    );
    if import.skipped > 0 {
        let _ = write!(
            message,
            "; {} entry(ies) skipped (bad or duplicate URL)",
            import.skipped
        );
    }
    message.push('.');
    Ok(message)
}

fn render_feed_list(feeds: &[Feed]) -> String {
    if feeds.is_empty() {
        return "No feeds yet. Add one with `gleaner feeds add <url>` or `gleaner feeds import <opml>`.\n"
            .to_owned();
    }
    let mut out = String::new();
    for feed in feeds {
        let name = feed.title.as_deref().unwrap_or("(untitled)");
        let _ = writeln!(
            out,
            "{:>4}  {}  {}  [{} item(s){}]",
            feed.id,
            name,
            display_url(&feed.url),
            feed.item_count,
            match (&feed.last_error, &feed.last_fetched_at) {
                (Some(error), _) => format!(", last fetch failed: {error}"),
                (None, Some(at)) => format!(", fetched {at}"),
                (None, None) => ", never fetched".to_owned(),
            }
        );
    }
    out
}

fn render_cycle(report: &CycleReport) -> String {
    let fetch = &report.fetch;
    let mut out = format!(
        "Fetched {} feed(s): {} updated, {} unchanged, {} failed; {} new item(s).\n",
        fetch.feeds, fetch.updated, fetch.not_modified, fetch.failed, fetch.new_items
    );
    for (id, error) in &fetch.errors {
        let _ = writeln!(out, "  feed {id}: {error}");
    }
    let score = &report.score;
    let _ = writeln!(
        out,
        "Scored {} of {} pending item(s) in {} AI call(s).",
        score.scored, score.candidates, score.calls
    );
    out
}

#[cfg(test)]
mod tests {
    use gleaner_feeds::Feed;

    use super::*;

    fn store() -> Store {
        Store::new(Database::open_in_memory().unwrap())
    }

    #[test]
    fn importing_the_sample_opml_subscribes_and_is_idempotent() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../gleaner-feeds/tests/fixtures/sample.opml");
        let store = store();
        let first = import(&store, &path).unwrap();
        assert!(
            first.starts_with("Imported 3 new feed(s); 0 already subscribed"),
            "{first}"
        );
        let second = import(&store, &path).unwrap();
        assert!(
            second.starts_with("Imported 0 new feed(s); 3 already subscribed"),
            "{second}"
        );
        assert_eq!(store.list_feeds().unwrap().len(), 3);
    }

    #[test]
    fn a_missing_or_invalid_opml_file_is_an_error() {
        let store = store();
        assert!(import(&store, Path::new("definitely-missing.opml")).is_err());
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.opml");
        std::fs::write(&bad, "not xml").unwrap();
        assert!(import(&store, &bad).is_err());
    }

    #[test]
    fn feed_list_shows_state_and_hides_url_credentials() {
        assert!(render_feed_list(&[]).starts_with("No feeds yet"));
        let feed = Feed {
            id: 7,
            url: "https://user:secret@a.example/feed.xml?token=1".into(),
            title: Some("A".into()),
            site_url: None,
            etag: None,
            last_modified: None,
            last_fetched_at: None,
            last_error: Some("boom".into()),
            consecutive_failures: 1,
            item_count: 4,
        };
        let text = render_feed_list(&[feed]);
        assert!(text.contains("https://a.example/feed.xml"), "{text}");
        assert!(
            text.contains("4 item(s), last fetch failed: boom"),
            "{text}"
        );
        assert!(
            !text.contains("secret") && !text.contains("token"),
            "{text}"
        );
    }
}
