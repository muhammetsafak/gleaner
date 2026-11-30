//! Shared helpers for the integration tests.
#![allow(dead_code)]

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gleaner_ai::{FakeProvider, Registry, Task};
use gleaner_core::Database;
use gleaner_core::config::FeedsConfig;
use gleaner_feeds::{Pipeline, Store};

pub const TECH_FEED: &str = include_str!("../fixtures/dated/tech.xml");
pub const SECURITY_FEED: &str = include_str!("../fixtures/dated/security.xml");
pub const WORLD_FEED: &str = include_str!("../fixtures/dated/world.xml");
pub const SAMPLE_OPML: &str = include_str!("../fixtures/sample.opml");

/// The pinned "now" of the tests; the fixtures' dates are a few days before it.
pub fn clock_now() -> DateTime<Utc> {
    "2026-11-25T12:00:00Z".parse().expect("time")
}

/// A pipeline over an in-memory database whose `feed_score` task is served by `fake`.
pub fn pipeline(fake: &FakeProvider, config: FeedsConfig) -> Pipeline {
    let mut registry = Registry::new();
    registry.insert(Arc::new(fake.clone()));
    registry.route(Task::FeedScore, "fake").expect("route");
    Pipeline::new(
        Database::open_in_memory().expect("database"),
        Arc::new(registry),
        config,
    )
    .expect("pipeline")
    .with_clock(clock_now)
}

/// A pipeline whose registry has no route for `feed_score`.
pub fn unrouted_pipeline(config: FeedsConfig) -> Pipeline {
    Pipeline::new(
        Database::open_in_memory().expect("database"),
        Arc::new(Registry::new()),
        config,
    )
    .expect("pipeline")
    .with_clock(clock_now)
}

/// The position of `title` in a scoring prompt's "Headlines to score" section.
pub fn index_of(prompt: &str, title: &str) -> usize {
    let section = prompt
        .split("## Headlines to score")
        .nth(1)
        .expect("headlines section");
    section
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix('[')?;
            let (index, text) = rest.split_once("] ")?;
            text.starts_with(title)
                .then(|| index.parse().expect("index"))
        })
        .unwrap_or_else(|| panic!("{title:?} is not in the prompt:\n{prompt}"))
}

/// A scripted answer: `(index, score)` pairs.
pub fn answer(scores: &[(usize, u32)]) -> String {
    let entries: Vec<_> = scores
        .iter()
        .map(|(index, score)| {
            serde_json::json!({
                "index": index,
                "score": score,
                "reason": format!("reason {index}"),
                "summary": format!("summary {index}"),
            })
        })
        .collect();
    serde_json::json!({ "scores": entries }).to_string()
}

pub fn titles(store: &Store) -> Vec<String> {
    store
        .brief_items(0, 100, "2000-01-01T00:00:00Z".parse().unwrap())
        .expect("brief")
        .into_iter()
        .map(|item| item.title)
        .collect()
}
