//! Request guard for the local web interface.
//!
//! Every request passes three checks before a handler runs:
//!
//! 1. **Host header** must be `127.0.0.1:<port>` or `localhost:<port>`. A DNS-rebinding page
//!    reaches the server under its own name, so it is refused.
//! 2. **Origin header** (when a browser sends one) must be one of those same origins on
//!    anything but `GET`/`HEAD`.
//! 3. **CSRF token** on every state-changing request: the per-process secret embedded in the
//!    pages, sent as the `X-CSRF-Token` header (htmx), a `csrf_token` form field, or a
//!    `csrf_token` query parameter (multipart uploads, which cannot carry a field the guard
//!    can read without buffering the file).
//!
//! The guard also stamps the security headers on every response, including the refusals.

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};

use super::AppState;

/// Header htmx requests carry the CSRF token in.
pub const CSRF_HEADER: &str = "x-csrf-token";
/// Form field and query parameter name of the CSRF token.
pub const CSRF_FIELD: &str = "csrf_token";

/// Largest urlencoded body the guard buffers to look for the CSRF field.
const MAX_FORM_BYTES: usize = 64 * 1024;

/// Content-Security-Policy: scripts, styles and images only from this origin. htmx is
/// configured (see `base.html`) not to evaluate code or inject inline styles.
const CONTENT_SECURITY_POLICY_VALUE: &str = "default-src 'none'; script-src 'self'; \
    style-src 'self'; img-src 'self'; connect-src 'self'; form-action 'self'; \
    base-uri 'none'; frame-ancestors 'none'";

/// A fresh 256-bit token, hex encoded.
pub fn generate_token() -> String {
    let bytes: [u8; 32] = rand::random();
    let mut token = String::with_capacity(64);
    for byte in bytes {
        token.push_str(&format!("{byte:02x}"));
    }
    token
}

/// Compares two strings without stopping at the first difference.
fn constant_time_eq(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

/// The value of `name` in an urlencoded string (`a=1&b=2`). The token is hex, so no percent
/// decoding is needed: an encoded value simply fails to match.
fn find_param<'a>(encoded: &'a str, name: &str) -> Option<&'a str> {
    encoded.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then_some(value)
    })
}

/// Whether `authority` (`host:port`) names this server.
fn is_own_authority(authority: &str, port: u16) -> bool {
    let Some((host, given_port)) = authority.rsplit_once(':') else {
        return false;
    };
    given_port == port.to_string()
        && (host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost"))
}

fn request_authority(request: &Request) -> Option<String> {
    request
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or_else(|| request.uri().authority().map(|a| a.as_str().to_owned()))
}

fn origin_is_own(headers: &HeaderMap, port: u16) -> bool {
    match headers.get(ORIGIN) {
        None => true,
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|origin| origin.strip_prefix("http://"))
            .is_some_and(|authority| is_own_authority(authority, port)),
    }
}

fn is_htmx(headers: &HeaderMap) -> bool {
    headers.contains_key("hx-request")
}

fn forbidden(reason: &'static str) -> Response {
    (
        StatusCode::FORBIDDEN,
        [(CONTENT_TYPE, "text/plain; charset=utf-8")],
        reason,
    )
        .into_response()
}

/// The token was missing or stale (the server restarted since the page was opened). htmx
/// reloads the page to pick up a fresh token; a plain form post gets an explanation.
fn csrf_refused(htmx: bool) -> Response {
    let mut response = (
        StatusCode::FORBIDDEN,
        Html(
            "<!DOCTYPE html><html lang=\"tr\"><meta charset=\"utf-8\">\
             <title>Gleaner</title><p>Sayfanın güvenlik anahtarı geçersiz; sayfa uzun süre \
             açık kaldı ya da Gleaner yeniden başladı. Sayfayı yenileyip işlemi tekrar dene.</p>\
             <p><a href=\"/\">Brifinge dön</a></p>",
        ),
    )
        .into_response();
    if htmx {
        response
            .headers_mut()
            .insert("hx-refresh", HeaderValue::from_static("true"));
    }
    response
}

/// Middleware: Host, Origin and CSRF checks, then security headers on the response.
pub async fn guard(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let mut response = check_and_run(&state, request, next).await;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY_VALUE),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // Not `no-referrer`: with it browsers send `Origin: null` on same-origin form posts, which
    // the Origin check above has to refuse. Links to other sites carry `rel="noreferrer"`.
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    headers
        .entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

async fn check_and_run(state: &AppState, request: Request, next: Next) -> Response {
    let port = state.port();
    match request_authority(&request) {
        Some(authority) if is_own_authority(&authority, port) => {}
        _ => return forbidden("Forbidden: unexpected Host header"),
    }

    let safe_method = matches!(*request.method(), Method::GET | Method::HEAD);
    if safe_method {
        return next.run(request).await;
    }

    if !origin_is_own(request.headers(), port) {
        return forbidden("Forbidden: cross-origin request");
    }
    let htmx = is_htmx(request.headers());

    let request = match with_verified_token(state, request).await {
        Ok(request) => request,
        Err(Rejection::Csrf) => return csrf_refused(htmx),
        Err(Rejection::TooLarge) => {
            return super::error_page(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Gönderilen veri çok büyük",
                "Form verisi izin verilen boyutu aşıyor. Metni kısaltıp tekrar dene.",
            );
        }
    };
    next.run(request).await
}

enum Rejection {
    Csrf,
    TooLarge,
}

/// Looks for the token in the header, the query string and (urlencoded bodies) the form. The
/// body is buffered and put back, so the handler still reads it.
async fn with_verified_token(state: &AppState, request: Request) -> Result<Request, Rejection> {
    let token = state.csrf_token();
    let matches = |candidate: &str| constant_time_eq(candidate, token);

    if request
        .headers()
        .get(CSRF_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(matches)
    {
        return Ok(request);
    }
    if request
        .uri()
        .query()
        .and_then(|query| find_param(query, CSRF_FIELD))
        .is_some_and(matches)
    {
        return Ok(request);
    }

    let urlencoded = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .to_ascii_lowercase()
                .starts_with("application/x-www-form-urlencoded")
        });
    if !urlencoded {
        return Err(Rejection::Csrf);
    }

    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, MAX_FORM_BYTES)
        .await
        .map_err(|_| Rejection::TooLarge)?;
    let found = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|text| find_param(text, CSRF_FIELD))
        .is_some_and(matches);
    if found {
        Ok(Request::from_parts(parts, Body::from(bytes)))
    } else {
        Err(Rejection::Csrf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_authority_needs_loopback_name_and_exact_port() {
        assert!(is_own_authority("127.0.0.1:7878", 7878));
        assert!(is_own_authority("localhost:7878", 7878));
        assert!(is_own_authority("LocalHost:7878", 7878));
        assert!(!is_own_authority("127.0.0.1:7879", 7878));
        assert!(!is_own_authority("127.0.0.1", 7878));
        assert!(!is_own_authority("evil.example:7878", 7878));
        assert!(!is_own_authority("127.0.0.1.evil.example:7878", 7878));
        assert!(!is_own_authority("[::1]:7878", 7878));
    }

    #[test]
    fn tokens_are_unique_hex_of_the_expected_length() {
        let (a, b) = (generate_token(), generate_token());
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn constant_time_eq_matches_equality() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn find_param_picks_the_named_pair() {
        assert_eq!(
            find_param("a=1&csrf_token=xyz&b=2", "csrf_token"),
            Some("xyz")
        );
        assert_eq!(find_param("a=1&b=2", "csrf_token"), None);
        assert_eq!(find_param("xcsrf_token=1", "csrf_token"), None);
    }
}
