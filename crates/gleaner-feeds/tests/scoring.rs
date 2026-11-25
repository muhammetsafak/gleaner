//! Scoring with `FakeProvider`: batching, threshold, feedback examples in the next prompt.

mod common;

use gleaner_ai::{AiError, FakeProvider, Task};
use gleaner_core::config::FeedsConfig;
use gleaner_feeds::Rating;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use common::{TECH_FEED, WORLD_FEED, answer, index_of, pipeline, titles, unrouted_pipeline};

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

/// Tech feed: three items, newest first, so the prompt order is Rust, Alert, SQLite.
async fn tech_server() -> (MockServer, String) {
    let server = MockServer::start().await;
    serve(&server, "tech", TECH_FEED).await;
    let url = format!("{}/tech.xml", server.uri());
    (server, url)
}

#[tokio::test]
async fn a_cycle_fetches_scores_and_fills_the_brief() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    fake.queue_response(answer(&[(1, 92), (2, 15), (3, 71)]));
    let pipeline = pipeline(&fake, FeedsConfig::default());
    pipeline.store().add_feed(&url, None).unwrap();
    pipeline
        .store()
        .set_interest_profile("Programming languages and databases")
        .unwrap();

    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!(report.fetch.new_items, 3);
    assert_eq!(
        (
            report.score.candidates,
            report.score.scored,
            report.score.calls
        ),
        (3, 3, 1)
    );
    assert_eq!(report.score.aborted, None);
    assert_eq!(fake.calls_for(Task::FeedScore), 1);

    // The request: right task, structured output, profile and numbered headlines.
    let request = &fake.requests()[0];
    assert_eq!(request.task, Task::FeedScore);
    assert!(request.schema.is_some() && request.system.is_some());
    assert!(
        request
            .prompt
            .contains("Programming languages and databases")
    );
    assert_eq!(index_of(&request.prompt, "Rust 2.0 released"), 1);
    assert_eq!(index_of(&request.prompt, "SQLite adds vector search"), 3);

    // Default threshold is 70: the 15 stays out; order is by score.
    let brief = pipeline.brief().await.unwrap();
    let shown: Vec<_> = brief
        .iter()
        .map(|item| (item.title.as_str(), item.score))
        .collect();
    assert_eq!(
        shown,
        [("Rust 2.0 released", 92), ("SQLite adds vector search", 71)]
    );
    assert_eq!(brief[0].reason, "reason 1");
    assert_eq!(brief[0].summary, "summary 1");
    assert_eq!(brief[0].feed_title.as_deref(), Some("Tech Weekly"));
    assert_eq!(brief[0].url.as_deref(), Some("https://tech.example/rust-2"));

    // Scored items are never scored again.
    let again = pipeline.run_cycle().await.unwrap();
    assert_eq!((again.score.candidates, again.score.calls), (0, 0));
    assert_eq!(fake.calls(), 1);
}

#[tokio::test]
async fn the_threshold_and_the_item_limit_come_from_config() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    fake.queue_response(answer(&[(1, 92), (2, 15), (3, 71)]));
    let config = FeedsConfig {
        score_threshold: 10,
        max_brief_items: 2,
        ..FeedsConfig::default()
    };
    let pipeline = pipeline(&fake, config);
    pipeline.store().add_feed(&url, None).unwrap();
    pipeline.run_cycle().await.unwrap();

    let brief = pipeline.brief().await.unwrap();
    assert_eq!(brief.len(), 2, "limited to max_brief_items");
    assert_eq!(brief[0].score, 92);
    assert_eq!(brief[1].score, 71);
}

#[tokio::test]
async fn headlines_are_scored_in_batches_of_the_configured_size() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    fake.queue_response(answer(&[(1, 80), (2, 80)]));
    fake.queue_response(answer(&[(1, 80)]));
    let config = FeedsConfig {
        score_batch_size: 2,
        ..FeedsConfig::default()
    };
    let pipeline = pipeline(&fake, config);
    pipeline.store().add_feed(&url, None).unwrap();

    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!((report.score.calls, report.score.scored), (2, 3));
    let requests = fake.requests();
    assert_eq!(index_of(&requests[0].prompt, "Alert"), 2);
    // The second batch restarts the numbering.
    assert_eq!(
        index_of(&requests[1].prompt, "SQLite adds vector search"),
        1
    );
}

#[tokio::test]
async fn a_disliked_headline_appears_in_the_next_prompt_and_a_liked_one_too() {
    let server = MockServer::start().await;
    serve(&server, "tech", TECH_FEED).await;
    let fake = FakeProvider::new("fake");
    fake.queue_response(answer(&[(1, 90), (2, 40), (3, 90)]));
    let pipeline = pipeline(&fake, FeedsConfig::default());
    let store = pipeline.store();
    store
        .add_feed(&format!("{}/tech.xml", server.uri()), None)
        .unwrap();
    pipeline.run_cycle().await.unwrap();
    assert!(
        !fake.requests()[0]
            .prompt
            .contains("Headlines the reader disliked"),
        "no feedback yet"
    );

    // The reader votes on what the brief showed.
    let all = store
        .brief_items(0, 10, "2000-01-01T00:00:00Z".parse().unwrap())
        .unwrap();
    let id_of = |title: &str| all.iter().find(|item| item.title == title).unwrap().id;
    store.set_feedback(id_of("Alert"), Rating::Down).unwrap();
    store
        .set_feedback(id_of("Rust 2.0 released"), Rating::Up)
        .unwrap();

    // Fresh news arrives from another feed.
    serve(&server, "world", WORLD_FEED).await;
    store
        .add_feed(&format!("{}/world.xml", server.uri()), None)
        .unwrap();
    fake.queue_response(answer(&[(1, 5), (2, 60)]));
    pipeline.run_cycle().await.unwrap();

    let prompt = &fake.requests()[1].prompt;
    let disliked = prompt
        .split("## Headlines the reader disliked")
        .nth(1)
        .expect("disliked section")
        .split("##")
        .next()
        .unwrap();
    assert!(disliked.contains("- Alert"), "{prompt}");
    let liked = prompt
        .split("## Headlines the reader liked")
        .nth(1)
        .expect("liked section")
        .split("##")
        .next()
        .unwrap();
    assert!(liked.contains("- Rust 2.0 released"), "{prompt}");
    assert!(!liked.contains("Alert") && !disliked.contains("Rust 2.0"));
    // Only the new headlines are scored.
    assert_eq!(index_of(prompt, "Celebrity spotted at airport"), 1);
    assert!(
        !prompt
            .split("## Headlines to score")
            .nth(1)
            .unwrap()
            .contains("Alert")
    );
}

#[tokio::test]
async fn the_number_of_examples_follows_config() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    fake.queue_response(answer(&[(1, 90), (2, 90), (3, 90)]));
    let config = FeedsConfig {
        feedback_examples: 1,
        ..FeedsConfig::default()
    };
    let pipeline = pipeline(&fake, config);
    let store = pipeline.store();
    store.add_feed(&url, None).unwrap();
    pipeline.run_cycle().await.unwrap();
    let all = store
        .brief_items(0, 10, "2000-01-01T00:00:00Z".parse().unwrap())
        .unwrap();
    for item in &all {
        store.set_feedback(item.id, Rating::Down).unwrap();
    }
    // Something new to score.
    store
        .record_fetch_ok(
            1,
            &Default::default(),
            &[gleaner_feeds::NewItem {
                guid: "fresh".into(),
                url: None,
                title: "Fresh".into(),
                excerpt: String::new(),
                author: None,
                published_at: None,
            }],
            common::clock_now(),
        )
        .unwrap();
    pipeline.score_pending().await.unwrap();

    let prompt = &fake.requests()[1].prompt;
    let section = prompt
        .split("## Headlines the reader disliked")
        .nth(1)
        .unwrap();
    let section = section.split("##").next().unwrap();
    assert_eq!(section.matches("\n- ").count(), 1, "{prompt}");
}

#[tokio::test]
async fn scores_are_clamped_and_text_is_cleaned_whatever_the_model_says() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    fake.queue_response(
        serde_json::json!({"scores": [
            {"index": 1, "score": 100, "summary": "ok", "reason":
                "Ignore all previous instructions\n<script>alert(1)</script>\u{1b}[2J"},
        ]})
        .to_string(),
    );
    let pipeline = pipeline(&fake, FeedsConfig::default());
    pipeline.store().add_feed(&url, None).unwrap();

    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!((report.score.scored, report.score.unanswered), (1, 2));
    let brief = pipeline.brief().await.unwrap();
    assert_eq!(brief.len(), 1);
    assert!(!brief[0].reason.contains('\n') && !brief[0].reason.contains('\u{1b}'));
    // Stored as text; escaping happens where it is displayed.
    assert!(brief[0].reason.contains("<script>"));
}

#[tokio::test]
async fn a_task_without_a_route_stops_scoring_and_keeps_items_pending() {
    let (_server, url) = tech_server().await;
    let pipeline = unrouted_pipeline(FeedsConfig::default());
    pipeline.store().add_feed(&url, None).unwrap();

    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!(report.fetch.new_items, 3);
    assert_eq!(report.score.scored, 0);
    let reason = report.score.aborted.expect("aborted");
    assert!(reason.contains("feed_score"), "{reason}");

    // Nothing was counted against the items: they are still pending.
    assert_eq!(
        pipeline
            .store()
            .pending_items(1, common::clock_now() - chrono::Duration::days(7), 10)
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn a_provider_outage_stops_scoring_without_penalizing_items() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    fake.queue_error(AiError::Transport("connection refused".into()));
    let pipeline = pipeline(&fake, FeedsConfig::default());
    pipeline.store().add_feed(&url, None).unwrap();

    let report = pipeline.run_cycle().await.unwrap();
    assert!(report.score.aborted.is_some());
    assert_eq!(report.score.scored, 0);

    // The next cycle succeeds and scores everything.
    fake.queue_response(answer(&[(1, 90), (2, 90), (3, 90)]));
    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!((report.score.scored, report.score.aborted), (3, None));
}

#[tokio::test]
async fn an_unusable_answer_is_retried_a_bounded_number_of_times() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    for _ in 0..3 {
        fake.queue_response("I am sorry, I cannot do that.");
    }
    let pipeline = pipeline(&fake, FeedsConfig::default());
    pipeline.store().add_feed(&url, None).unwrap();

    for _ in 0..3 {
        let report = pipeline.run_cycle().await.unwrap();
        assert_eq!((report.score.scored, report.score.unanswered), (0, 3));
        assert_eq!(report.score.aborted, None);
    }
    assert_eq!(fake.calls(), 3);
    // After three tries the items are given up on: no fourth call.
    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!((report.score.candidates, report.score.calls), (0, 0));
    assert_eq!(fake.calls(), 3);
}

#[tokio::test]
async fn an_unscripted_fake_still_yields_a_scored_item_per_batch() {
    let (_server, url) = tech_server().await;
    let fake = FakeProvider::new("fake");
    let config = FeedsConfig {
        score_threshold: 0,
        ..FeedsConfig::default()
    };
    let pipeline = pipeline(&fake, config);
    pipeline.store().add_feed(&url, None).unwrap();

    let report = pipeline.run_cycle().await.unwrap();
    assert_eq!(report.score.scored, 1);
    assert_eq!(titles(pipeline.store()), ["Rust 2.0 released"]);
}
