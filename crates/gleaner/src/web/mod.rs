//! Local web interface.
//!
//! The router is empty for now; pages, the Host header check and CSRF protection arrive in
//! phase 04.

use axum::Router;

/// Builds the application router.
pub fn router() -> Router {
    Router::new()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn empty_router_answers_404() {
        let response = router()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
