//! OPML import, conditional GET and deduplication, against a mock HTTP server.

mod common;

use gleaner_ai::FakeProvider;
use gleaner_core::config::FeedsConfig;
use gleaner_feeds::opml::parse_opml;
use gleaner_feeds::{FeedOutcome, Pipeline};
use wiremock::matchers::{header, header_regex, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{SAMPLE_OPML, SECURITY_FEED, TECH_FEED, pipeline};

fn pipeline_without_ai() -> Pipeline {
    pipeline(&FakeProvider::new("fake"), FeedsConfig::default())
}

fn xml(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "application/rss+xml")
        .set_body_string(body)
}

#[tokio::test]
async fn the_sample_opml_fixture_imports_three_feeds() {
    let pipeline = pipeline_without_ai();
    let import = parse_opml(SAMPLE_OPML).unwrap();
    let report = pipeline.store().import_feeds(&import.feeds).unwrap();
    assert_eq!((report.added, report.already_subscribed), (3, 0));
    let feeds = pipeline.store().list_feeds().unwrap();
    assert_eq!(feeds.len(), 3);
    assert_eq!(feeds[1].title.as_deref(), Some("Security Notes"));
}

#[tokio::test]
async fn a_second_fetch_sends_validators_and_a_304_costs_nothing() {
    let server = MockServer::start().await;
    // The conditional request is matched first; anything else gets the full document.
    Mock::given(method("GET"))
        .and(path("/tech.xml"))
        .and(header("if-none-match", "\"v1\""))
        // `header` would split the date at its comma.
        .and(header_regex(
            "if-modified-since",
            "^Tue, 24 Nov 2026 08:00:00 GMT$",
        ))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tech.xml"))
        .respond_with(
            xml(TECH_FEED)
                .insert_header("etag", "\"v1\"")
                .insert_header("last-modified", "Tue, 24 Nov 2026 08:00:00 GMT"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let pipeline = pipeline_without_ai();
    let url = format!("{}/tech.xml", server.uri());
    let id = pipeline.store().add_feed(&url, None).unwrap().id;

    let first = pipeline.fetch_all().await.unwrap();
    assert_eq!(
        (first.updated, first.not_modified, first.new_items),
        (1, 0, 3)
    );
    let feed = &pipeline.store().list_feeds().unwrap()[0];
    assert_eq!(feed.id, id);
    assert_eq!(feed.title.as_deref(), Some("Tech Weekly"));
    assert_eq!(feed.etag.as_deref(), Some("\"v1\""));
    assert_eq!(feed.item_count, 3);

    let second = pipeline.fetch_all().await.unwrap();
    assert_eq!(
        (second.updated, second.not_modified, second.new_items),
        (0, 1, 0)
    );
    assert_eq!(pipeline.store().counts().unwrap().items, 3);
    // `expect(1)` on both mocks is verified when the server drops.
}

#[tokio::test]
async fn refetching_an_unchanged_document_adds_nothing_and_a_new_entry_adds_one() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tech.xml"))
        .respond_with(xml(TECH_FEED))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    let with_new_entry = TECH_FEED.replace(
        "<item>",
        "<item><title>Brand new</title><link>https://tech.example/new</link>\
         <guid isPermaLink=\"false\">tech-9</guid></item><item>",
    );
    Mock::given(method("GET"))
        .and(path("/tech.xml"))
        .respond_with(xml(&with_new_entry))
        .mount(&server)
        .await;

    let pipeline = pipeline_without_ai();
    pipeline
        .store()
        .add_feed(&format!("{}/tech.xml", server.uri()), None)
        .unwrap();

    assert_eq!(pipeline.fetch_all().await.unwrap().new_items, 3);
    // No validators were sent back, so the server answered 200 with the same entries.
    let again = pipeline.fetch_all().await.unwrap();
    assert_eq!((again.updated, again.new_items), (1, 0));
    // The third answer carries one more entry.
    assert_eq!(pipeline.fetch_all().await.unwrap().new_items, 1);
    assert_eq!(pipeline.store().counts().unwrap().items, 4);
}

#[tokio::test]
async fn the_same_article_in_two_feeds_is_stored_once() {
    let server = MockServer::start().await;
    let syndicated = r#"<rss version="2.0"><channel><title>Mirror</title>
        <item><title>Rust 2.0 released</title>
        <link>https://tech.example/rust-2?utm_source=mirror#comments</link>
        <guid>mirror-77</guid></item></channel></rss>"#;
    Mock::given(method("GET"))
        .and(path("/tech.xml"))
        .respond_with(xml(TECH_FEED))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mirror.xml"))
        .respond_with(xml(syndicated))
        .mount(&server)
        .await;

    let pipeline = pipeline_without_ai();
    let store = pipeline.store();
    store
        .add_feed(&format!("{}/tech.xml", server.uri()), None)
        .unwrap();
    store
        .add_feed(&format!("{}/mirror.xml", server.uri()), None)
        .unwrap();

    // Both feeds are fetched concurrently, so which one wins the article is not fixed; the
    // total is.
    let report = pipeline.fetch_all().await.unwrap();
    assert_eq!(report.new_items, 3);
    assert_eq!(store.counts().unwrap().items, 3);
}

#[tokio::test]
async fn failures_are_recorded_per_feed_and_do_not_stop_the_others() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ok.xml"))
        .respond_with(xml(SECURITY_FEED).insert_header("etag", "\"ok\""))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/down.xml"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/html.xml"))
        .respond_with(xml("<html><body>not a feed</body></html>"))
        .mount(&server)
        .await;

    let pipeline = pipeline_without_ai();
    let store = pipeline.store();
    for name in ["ok", "down", "html"] {
        store
            .add_feed(&format!("{}/{name}.xml", server.uri()), None)
            .unwrap();
    }

    let report = pipeline.fetch_all().await.unwrap();
    assert_eq!((report.updated, report.failed, report.new_items), (1, 2, 2));
    let messages: Vec<_> = report
        .errors
        .iter()
        .map(|(_, text)| text.as_str())
        .collect();
    assert!(messages[0].contains("503"), "{messages:?}");
    assert!(messages[1].contains("cannot parse"), "{messages:?}");

    let feeds = store.list_feeds().unwrap();
    assert_eq!(feeds[0].consecutive_failures, 0);
    assert_eq!(feeds[1].consecutive_failures, 1);
    assert!(feeds[1].last_error.as_deref().unwrap().contains("503"));
    assert_eq!(feeds[2].consecutive_failures, 1);

    // A later success clears the error.
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/down.xml"))
        .respond_with(xml(TECH_FEED))
        .mount(&server)
        .await;
    let down = &feeds[1];
    assert!(matches!(
        pipeline.fetch_feed(down).await,
        FeedOutcome::Updated { new_items: 3 }
    ));
    let healed = &store.list_feeds().unwrap()[1];
    assert_eq!(
        (healed.consecutive_failures, healed.last_error.as_deref()),
        (0, None)
    );
}

#[tokio::test]
async fn unreachable_hosts_and_oversized_documents_are_failures_not_panics() {
    let server = MockServer::start().await;
    let huge = "x".repeat(gleaner_feeds::fetch::MAX_BODY_BYTES + 1);
    Mock::given(method("GET"))
        .and(path("/huge.xml"))
        .respond_with(xml(&huge))
        .mount(&server)
        .await;

    let pipeline = pipeline_without_ai();
    let store = pipeline.store();
    store
        .add_feed(&format!("{}/huge.xml", server.uri()), None)
        .unwrap();
    // Nothing listens on port 9 of the loopback interface.
    store.add_feed("http://127.0.0.1:9/feed.xml", None).unwrap();

    let report = pipeline.fetch_all().await.unwrap();
    assert_eq!(report.failed, 2, "{report:?}");
    assert!(report.errors[0].1.contains("larger than"), "{report:?}");
    assert!(!report.errors[1].1.is_empty());
}
