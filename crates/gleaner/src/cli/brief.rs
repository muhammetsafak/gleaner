//! `gleaner brief`.

use chrono::Utc;
use clap::Args;
use gleaner_core::AppPaths;
use gleaner_core::config::FeedsConfig;
use gleaner_feeds::store::BRIEF_WINDOW_DAYS;
use gleaner_feeds::{BriefItem, Counts, Rating, Store};
use std::fmt::Write as _;

use super::feeds::open_runtime;

#[derive(Debug, Args)]
pub struct BriefArgs {
    /// Print the brief as plain text instead of opening the web page.
    #[arg(long)]
    pub stdout: bool,
}

pub async fn run(paths: &AppPaths, args: BriefArgs) -> anyhow::Result<()> {
    if !args.stdout {
        anyhow::bail!(
            "the web brief is not available yet; use `gleaner brief --stdout` for a text brief"
        );
    }
    let (config, database) = open_runtime(paths)?;
    let store = Store::new(database);
    let (threshold, limit) = (config.feeds.score_threshold, config.feeds.max_brief_items);
    let since = Utc::now() - chrono::Duration::days(BRIEF_WINDOW_DAYS);
    let items = store.brief_items(threshold, limit, since)?;
    let counts = store.counts()?;
    print!("{}", render_brief(&items, &counts, &config.feeds));
    Ok(())
}

/// The plain-text brief. Item text is already single-line plain text (it was cleaned when
/// stored), so it is safe to print to a terminal.
pub fn render_brief(items: &[BriefItem], counts: &Counts, config: &FeedsConfig) -> String {
    let mut out = String::new();
    if items.is_empty() {
        let _ = writeln!(
            out,
            "Nothing scored {} or higher yet.",
            config.score_threshold
        );
        if counts.items == 0 {
            out.push_str("No items stored. Run `gleaner feeds fetch` first.\n");
        } else if counts.unscored > 0 {
            let _ = writeln!(
                out,
                "{} item(s) are waiting for a score. Run `gleaner feeds fetch`; scoring needs the \
                 `feed_score` task routed to a provider under [ai.tasks].",
                counts.unscored
            );
        }
        return out;
    }

    let _ = writeln!(
        out,
        "Brief: {} item(s) scored {} or higher\n",
        items.len(),
        config.score_threshold
    );
    for (position, item) in items.iter().enumerate() {
        let mark = match item.rating {
            Some(Rating::Up) => " [liked]",
            Some(Rating::Down) => " [disliked]",
            None => "",
        };
        let _ = writeln!(
            out,
            "{:>2}. [{:>3}] {}{mark}",
            position + 1,
            item.score,
            item.title
        );
        let mut source = item.feed_title.clone().unwrap_or_default();
        if let Some(published) = item.published_at.as_deref() {
            if !source.is_empty() {
                source.push_str(", ");
            }
            source.push_str(published.get(..10).unwrap_or(published));
        }
        if !source.is_empty() {
            let _ = writeln!(out, "      {source}");
        }
        if !item.summary.is_empty() {
            let _ = writeln!(out, "      {}", item.summary);
        }
        if !item.reason.is_empty() {
            let _ = writeln!(out, "      Why: {}", item.reason);
        }
        if let Some(url) = &item.url {
            let _ = writeln!(out, "      {url}");
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, score: u8) -> BriefItem {
        BriefItem {
            id: 1,
            feed_id: 1,
            feed_title: Some("Feed".into()),
            title: title.into(),
            url: Some("https://a.example/1".into()),
            published_at: Some("2026-11-24T08:00:00Z".into()),
            score,
            reason: "matches your interests".into(),
            summary: "About a thing.".into(),
            rating: None,
        }
    }

    #[test]
    fn items_are_listed_with_score_summary_reason_and_link() {
        let mut liked = item("Second", 80);
        liked.rating = Some(Rating::Up);
        let text = render_brief(
            &[item("First", 92), liked],
            &Counts::default(),
            &FeedsConfig::default(),
        );
        assert!(
            text.contains("Brief: 2 item(s) scored 70 or higher"),
            "{text}"
        );
        assert!(text.contains(" 1. [ 92] First"), "{text}");
        assert!(text.contains(" 2. [ 80] Second [liked]"), "{text}");
        assert!(text.contains("Feed, 2026-11-24"), "{text}");
        assert!(text.contains("Why: matches your interests"), "{text}");
        assert!(text.contains("https://a.example/1"), "{text}");
    }

    #[test]
    fn an_empty_brief_says_what_to_do_next() {
        let config = FeedsConfig::default();
        let none = render_brief(&[], &Counts::default(), &config);
        assert!(none.contains("gleaner feeds fetch"), "{none}");
        let waiting = render_brief(
            &[],
            &Counts {
                feeds: 1,
                items: 5,
                scored: 0,
                unscored: 5,
            },
            &config,
        );
        assert!(
            waiting.contains("5 item(s) are waiting for a score"),
            "{waiting}"
        );
    }
}
