//! Conditional HTTP fetching of feed documents.
//!
//! A feed that sent an `ETag` or `Last-Modified` is asked again with `If-None-Match` /
//! `If-Modified-Since`; a `304` costs no body and no parsing. Responses are capped in size
//! (after decompression) and every request has a timeout.

use std::time::Duration;

use reqwest::header::{ETAG, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use reqwest::{Client, StatusCode, Url};

use crate::{Error, Result};

/// Largest feed document accepted, in bytes.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 5;
const MAX_VALIDATOR_BYTES: usize = 512;

/// Validators remembered from the previous fetch of a feed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Conditional {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// The server's answer to a conditional request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    NotModified,
    Modified {
        body: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

/// Checks that `raw` is an `http` or `https` URL with a host and returns it normalized
/// (fragment removed). Nothing else is ever fetched.
pub fn validate_feed_url(raw: &str) -> Result<String> {
    let mut url = Url::parse(raw.trim())
        .map_err(|_| Error::InvalidUrl("it is not an absolute URL".to_owned()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::InvalidUrl(
            "only http and https feeds are supported".to_owned(),
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(Error::InvalidUrl("it has no host".to_owned()));
    }
    url.set_fragment(None);
    Ok(url.to_string())
}

/// The URL without credentials and query, for logs and messages.
pub fn display_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => "<invalid url>".to_owned(),
    }
}

/// Fetches feed documents.
#[derive(Clone)]
pub struct Fetcher {
    client: Client,
}

impl Fetcher {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .user_agent(concat!("gleaner/", env!("CARGO_PKG_VERSION")))
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
            .build()
            .map_err(|error| Error::Fetch(format!("cannot build the HTTP client: {error}")))?;
        Ok(Self { client })
    }

    /// Fetches `url`, sending the validators in `condition`.
    ///
    /// Error messages name the host and path but never the credentials or query string.
    pub async fn fetch(&self, url: &str, condition: &Conditional) -> Result<Fetched> {
        let target = validate_feed_url(url)?;
        let shown = display_url(&target);
        let mut request = self.client.get(&target);
        if let Some(value) = header_value(condition.etag.as_deref()) {
            request = request.header(IF_NONE_MATCH, value);
        }
        if let Some(value) = header_value(condition.last_modified.as_deref()) {
            request = request.header(IF_MODIFIED_SINCE, value);
        }

        let mut response = request
            .send()
            .await
            .map_err(|error| Error::Fetch(format!("{shown}: {}", error.without_url())))?;
        let status = response.status();
        if status == StatusCode::NOT_MODIFIED {
            return Ok(Fetched::NotModified);
        }
        if !status.is_success() {
            return Err(Error::Fetch(format!(
                "{shown}: the server answered {status}"
            )));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_BODY_BYTES as u64)
        {
            return Err(too_large(&shown));
        }

        let etag = validator(response.headers().get(ETAG));
        let last_modified = validator(response.headers().get(LAST_MODIFIED));
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| Error::Fetch(format!("{shown}: {}", error.without_url())))?
        {
            if body.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(too_large(&shown));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Fetched::Modified {
            body,
            etag,
            last_modified,
        })
    }
}

fn too_large(shown: &str) -> Error {
    Error::Fetch(format!(
        "{shown}: the document is larger than {} MiB",
        MAX_BODY_BYTES / (1024 * 1024)
    ))
}

fn header_value(stored: Option<&str>) -> Option<HeaderValue> {
    stored.and_then(|value| HeaderValue::from_str(value).ok())
}

fn validator(value: Option<&HeaderValue>) -> Option<String> {
    let text = value?.to_str().ok()?.trim();
    (!text.is_empty() && text.len() <= MAX_VALIDATOR_BYTES).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_and_https_urls_are_accepted() {
        assert_eq!(
            validate_feed_url(" https://Example.com/feed.xml#frag ").unwrap(),
            "https://example.com/feed.xml"
        );
        for bad in [
            "ftp://example.com/feed",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "example.com/feed",
            "",
            "http://",
        ] {
            assert!(
                matches!(validate_feed_url(bad), Err(Error::InvalidUrl(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn display_url_drops_credentials_and_query() {
        let shown = display_url("https://user:secret@example.com/feed.xml?token=abc#x");
        assert_eq!(shown, "https://example.com/feed.xml");
        assert!(!shown.contains("secret") && !shown.contains("abc"));
    }
}
