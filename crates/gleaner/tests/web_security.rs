//! Host header, Origin and CSRF checks, and the security headers.

mod web_common;

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, HOST, ORIGIN};
use axum::http::{Request, StatusCode};
use web_common::{Harness, form_request, get_request, text};

fn with_host(host: &str, path: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header(HOST, host)
        .body(Body::empty())
        .expect("request")
}

fn post_with(headers: &[(&str, &str)], path: &str, body: String) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(HOST, "127.0.0.1:7878")
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body)).expect("request")
}

#[tokio::test]
async fn a_wrong_host_gets_403_on_every_page() {
    let app = Harness::new();
    for host in [
        "evil.example",
        "evil.example:7878",
        "127.0.0.1",
        "127.0.0.1:9999",
        "127.0.0.1.evil.example:7878",
        "[::1]:7878",
    ] {
        for path in ["/", "/feeds", "/settings", "/static/app.css", "/nope"] {
            let response = app.send(with_host(host, path)).await;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "Host {host:?} on {path}"
            );
        }
    }
}

#[tokio::test]
async fn a_request_without_a_host_gets_403() {
    let app = Harness::new();
    let request = Request::builder().uri("/").body(Body::empty()).unwrap();
    assert_eq!(app.send(request).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_loopback_names_with_the_right_port_are_served() {
    let app = Harness::new();
    for host in ["127.0.0.1:7878", "localhost:7878", "LOCALHOST:7878"] {
        let response = app.send(with_host(host, "/")).await;
        assert_eq!(response.status(), StatusCode::OK, "Host {host:?}");
    }
}

#[tokio::test]
async fn a_post_without_a_csrf_token_gets_403_and_changes_nothing() {
    let app = Harness::new();
    let ids = app.seed(&[("Item", None, "s", 90)]);
    let feedback_path = format!("/items/{}/feedback", ids[0]);
    let requests = [
        (
            "/feeds",
            "url=https%3A%2F%2Fnew.example%2Ffeed.xml".to_owned(),
        ),
        ("/feeds/1/delete", String::new()),
        ("/settings", "profile=hacked".to_owned()),
        (feedback_path.as_str(), "rating=up".to_owned()),
        ("/feeds/opml", String::new()),
    ];
    for (path, body) in requests {
        let response = app.send(form_request(path, body)).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(
        app.store.list_feeds().unwrap().len(),
        1,
        "feed list untouched"
    );
    assert_eq!(app.store.interest_profile().unwrap(), None);
    let items = app
        .store
        .brief_items(0, 10, chrono::DateTime::UNIX_EPOCH)
        .unwrap();
    assert_eq!(items[0].rating, None);
}

#[tokio::test]
async fn a_wrong_or_empty_token_gets_403() {
    let app = Harness::new();
    for body in [
        "rating=up&csrf_token=",
        "rating=up&csrf_token=nope",
        "rating=up&xcsrf_token=x",
    ] {
        let response = app
            .send(form_request("/items/1/feedback", body.to_owned()))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{body}");
    }
    let wrong_header = post_with(
        &[("x-csrf-token", "wrong")],
        "/settings",
        "profile=x".into(),
    );
    assert_eq!(app.send(wrong_header).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_htmx_request_with_a_stale_token_is_told_to_reload() {
    let app = Harness::new();
    let request = post_with(
        &[("hx-request", "true")],
        "/items/1/feedback",
        "rating=up&csrf_token=stale".into(),
    );
    let response = app.send(request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()["hx-refresh"], "true");
}

#[tokio::test]
async fn the_token_is_accepted_as_a_form_field_a_header_or_a_query_parameter() {
    let app = Harness::new();
    let token = app.token();

    let field = app.post_form("/settings", "profile=one").await;
    assert_eq!(field.status(), StatusCode::SEE_OTHER);

    let header = post_with(
        &[("x-csrf-token", &token)],
        "/settings",
        "profile=two".into(),
    );
    assert_eq!(app.send(header).await.status(), StatusCode::SEE_OTHER);

    let query = form_request(
        &format!("/settings?csrf_token={token}"),
        "profile=three".into(),
    );
    assert_eq!(app.send(query).await.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        app.store.interest_profile().unwrap().as_deref(),
        Some("three")
    );
}

#[tokio::test]
async fn a_cross_origin_post_is_refused_even_with_a_valid_token() {
    let app = Harness::new();
    let body = format!("profile=x&csrf_token={}", app.token());
    for origin in [
        "http://evil.example",
        "null",
        "https://127.0.0.1:7878",
        "http://127.0.0.1:1",
    ] {
        let request = post_with(&[(ORIGIN.as_str(), origin)], "/settings", body.clone());
        assert_eq!(
            app.send(request).await.status(),
            StatusCode::FORBIDDEN,
            "Origin {origin}"
        );
    }
    let same = post_with(
        &[(ORIGIN.as_str(), "http://127.0.0.1:7878")],
        "/settings",
        body,
    );
    assert_eq!(app.send(same).await.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_wrong_host_post_is_refused_even_with_a_valid_token() {
    let app = Harness::new();
    let request = Request::builder()
        .method("POST")
        .uri("/settings")
        .header(HOST, "evil.example:7878")
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("profile=x&csrf_token={}", app.token())))
        .unwrap();
    assert_eq!(app.send(request).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(app.store.interest_profile().unwrap(), None);
}

#[tokio::test]
async fn pages_carry_the_security_headers_and_the_token() {
    let app = Harness::new();
    let response = app.get("/").await;
    let headers = response.headers().clone();
    let csp = headers["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"),
        "{csp}"
    );
    assert!(
        !csp.contains("unsafe-inline") && !csp.contains("http"),
        "{csp}"
    );
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["referrer-policy"], "same-origin");
    assert_eq!(headers["cache-control"], "no-store");
    // The refusals carry them too.
    let refused = app.send(with_host("evil.example", "/")).await;
    assert!(refused.headers().contains_key("content-security-policy"));

    // The page embeds the token on forms, and no remote resource is referenced.
    let page = text(response).await;
    let feeds = text(app.get("/feeds").await).await;
    assert!(feeds.contains(&app.token()));
    assert!(
        !page.contains("http://") && !page.contains("https://"),
        "{page}"
    );
}

#[tokio::test]
async fn static_files_are_served_locally() {
    let app = Harness::new();
    let css = app.send(get_request("/static/app.css")).await;
    assert_eq!(css.status(), StatusCode::OK);
    assert!(
        css.headers()[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/css")
    );
    let js = app.send(get_request("/static/htmx.min.js")).await;
    assert_eq!(js.status(), StatusCode::OK);
    assert!(
        js.headers()[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    assert!(text(js).await.contains("htmx"));
    assert_eq!(
        app.send(get_request("/static/other.js")).await.status(),
        StatusCode::NOT_FOUND
    );
}
