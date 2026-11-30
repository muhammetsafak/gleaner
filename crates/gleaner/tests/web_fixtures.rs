//! End to end over the fixture feeds: wiremock serves them, `FakeProvider` scores them, the
//! brief page shows the result. This is the same path `gleaner serve` takes, minus the socket.

mod web_common;

use std::sync::Arc;

use gleaner_ai::{FakeProvider, Registry, Task};
use gleaner_core::Database;
use gleaner_core::config::FeedsConfig;
use gleaner_feeds::Pipeline;
use web_common::PORT;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TECH_FEED: &str = include_str!("../../gleaner-feeds/tests/fixtures/feeds/tech.xml");
const WORLD_FEED: &str = include_str!("../../gleaner-feeds/tests/fixtures/feeds/world.xml");

async fn serve(server: &MockServer, name: &str, body: &str) {
    Mock::given(method("GET"))
        .and(path(format!("/{name}.xml")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/rss+xml")
                .set_body_string(body.to_owned()),
        )
        .mount(server)
        .await;
}

fn scores(count: usize, score: u32) -> String {
    let entries: Vec<_> = (1..=count)
        .map(|index| {
            serde_json::json!({
                "index": index,
                "score": score,
                "reason": format!("matches your interests ({index})"),
                "summary": format!("fixture summary {index}"),
            })
        })
        .collect();
    serde_json::json!({ "scores": entries }).to_string()
}

#[tokio::test]
async fn items_from_the_fixture_feeds_appear_on_the_brief_page() {
    let server = MockServer::start().await;
    serve(&server, "tech", TECH_FEED).await;
    serve(&server, "world", WORLD_FEED).await;

    let fake = FakeProvider::new("fake");
    // All five items fit one scoring batch; the test only depends on each scoring above the
    // threshold, not on which prompt position is which headline.
    fake.queue_response(scores(5, 88));
    let mut registry = Registry::new();
    registry.insert(Arc::new(fake.clone()));
    registry.route(Task::FeedScore, "fake").unwrap();

    let database = Database::open_in_memory().unwrap();
    let pipeline =
        Pipeline::new(database.clone(), Arc::new(registry), FeedsConfig::default()).unwrap();
    for name in ["tech", "world"] {
        pipeline
            .store()
            .add_feed(&format!("{}/{name}.xml", server.uri()), None)
            .unwrap();
    }
    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!(report.fetch.new_items, 5);
    assert_eq!(report.score.aborted, None);

    let state = gleaner::web::AppState::new(
        gleaner_feeds::Store::new(database),
        FeedsConfig::default(),
        PORT,
    );
    let app = web_common::Harness {
        router: gleaner::web::router(state.clone()),
        store: pipeline.store().clone(),
        state,
    };
    let page = web_common::text(app.get("/").await).await;

    for title in [
        "Rust 2.0 released",
        "SQLite adds vector search",
        "Central bank holds interest rates",
    ] {
        assert!(page.contains(title), "{title} is missing:\n{page}");
    }
    assert!(
        page.contains("Tech Weekly") && page.contains("World Desk"),
        "{page}"
    );
    assert!(page.contains("fixture summary"), "{page}");
    assert!(!page.contains("Bugün önemli bir şey yok"));
}
