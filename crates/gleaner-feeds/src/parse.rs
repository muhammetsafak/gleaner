//! Feed documents to plain-text items.
//!
//! `feed-rs` handles RSS, Atom and JSON Feed. Everything that comes out is untrusted: markup
//! is flattened to text, control characters are removed, lengths are capped, and links are
//! kept only when they are absolute `http(s)` URLs.

use chrono::{DateTime, SecondsFormat, Utc};
use feed_rs::model::{Entry, Link, Text};
use gleaner_core::sanitize::html_to_text;
use reqwest::Url;
use sha2::{Digest, Sha256};

use crate::store::NewItem;
use crate::{Error, Result};

/// Most entries kept from one document.
pub const MAX_ITEMS_PER_FEED: usize = 200;

const MAX_TITLE_CHARS: usize = 300;
const MAX_EXCERPT_CHARS: usize = 600;
const MAX_AUTHOR_CHARS: usize = 200;
const MAX_GUID_BYTES: usize = 512;
const MAX_URL_BYTES: usize = 2048;

/// A parsed feed document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFeed {
    pub title: Option<String>,
    pub site_url: Option<String>,
    pub items: Vec<NewItem>,
}

/// Parses `bytes`, the document served at `feed_url`. Publication dates after `now` are
/// clamped to it.
pub fn parse_feed_at(bytes: &[u8], feed_url: &str, now: DateTime<Utc>) -> Result<ParsedFeed> {
    let feed = feed_rs::parser::Builder::new()
        .base_uri(Some(feed_url))
        .sanitize_content(false)
        .build()
        .parse(bytes)
        .map_err(|error| Error::Parse(error.to_string()))?;
    let base = Url::parse(feed_url).ok();

    let title = feed
        .title
        .as_ref()
        .map(|text| text_of(text, MAX_TITLE_CHARS))
        .filter(|title| !title.is_empty());
    let site_url = feed
        .links
        .iter()
        .find(|link| is_alternate(link))
        .or(feed.links.first())
        .and_then(|link| absolute_http_url(&link.href, base.as_ref()));

    let items = feed
        .entries
        .iter()
        .take(MAX_ITEMS_PER_FEED)
        .filter_map(|entry| item_of(entry, base.as_ref(), now))
        .collect();
    Ok(ParsedFeed {
        title,
        site_url,
        items,
    })
}

fn item_of(entry: &Entry, base: Option<&Url>, now: DateTime<Utc>) -> Option<NewItem> {
    let url = entry
        .links
        .iter()
        .find(|link| is_alternate(link))
        .or(entry.links.first())
        .and_then(|link| absolute_http_url(&link.href, base));
    let title = entry
        .title
        .as_ref()
        .map(|text| text_of(text, MAX_TITLE_CHARS))
        .unwrap_or_default();
    if title.is_empty() {
        return None;
    }

    let excerpt = entry
        .summary
        .as_ref()
        .map(|text| text_of(text, MAX_EXCERPT_CHARS))
        .filter(|text| !text.is_empty())
        .or_else(|| {
            let content = entry.content.as_ref()?;
            let body = content.body.as_deref()?;
            let is_html = content.content_type.subty().as_str().contains("html");
            Some(if is_html {
                normalize_text(&html_to_text(body), MAX_EXCERPT_CHARS)
            } else {
                normalize_text(body, MAX_EXCERPT_CHARS)
            })
        })
        .unwrap_or_default();

    let author = entry
        .authors
        .iter()
        .map(|person| normalize_text(person.name.as_deref().unwrap_or_default(), MAX_AUTHOR_CHARS))
        .find(|name| !name.is_empty());

    // A date in the future would pin the item to the top of every list.
    let published = entry
        .published
        .or(entry.updated)
        .map(|date| date.min(now).to_rfc3339_opts(SecondsFormat::Secs, true));

    Some(NewItem {
        guid: guid_of(&entry.id, url.as_deref(), &title),
        url,
        title,
        excerpt,
        author,
        published_at: published,
    })
}

/// The entry id, or a digest of it when it is unreasonably long. An entry without any id gets
/// one derived from its URL and title.
fn guid_of(id: &str, url: Option<&str>, title: &str) -> String {
    let id = id.trim();
    if id.is_empty() {
        return digest(&format!("{}\n{title}", url.unwrap_or_default()));
    }
    if id.len() > MAX_GUID_BYTES {
        return digest(id);
    }
    id.to_owned()
}

fn digest(text: &str) -> String {
    let hash = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(7 + hash.len() * 2);
    out.push_str("sha256:");
    for byte in hash {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn is_alternate(link: &Link) -> bool {
    link.rel
        .as_deref()
        .is_none_or(|rel| rel.eq_ignore_ascii_case("alternate"))
}

/// Resolves `href` against `base` and keeps it only when it is an `http(s)` URL.
fn absolute_http_url(href: &str, base: Option<&Url>) -> Option<String> {
    let href = href.trim();
    let url = match base {
        Some(base) => base.join(href).ok()?,
        None => Url::parse(href).ok()?,
    };
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let url = url.to_string();
    (url.len() <= MAX_URL_BYTES).then_some(url)
}

/// Plain text of a feed text construct: markup is flattened only when it is HTML.
fn text_of(text: &Text, max_chars: usize) -> String {
    if text.content_type.subty().as_str().contains("html") {
        normalize_text(&html_to_text(&text.content), max_chars)
    } else {
        normalize_text(&text.content, max_chars)
    }
}

/// Collapses whitespace, drops control characters and cuts the text at `max_chars` characters
/// (adding an ellipsis when something was removed). The result is a single line.
pub fn normalize_text(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
        .filter(|ch| !ch.is_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

/// Cuts `text` at `max_chars` characters, marking the cut with an ellipsis.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut cut: String = text.chars().take(keep).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-11-25T12:00:00Z".parse().unwrap()
    }

    fn parse(name: &str) -> ParsedFeed {
        let path = format!("{}/tests/fixtures/dated/{name}", env!("CARGO_MANIFEST_DIR"));
        let bytes = std::fs::read(&path).unwrap();
        parse_feed_at(&bytes, "https://example.com/feeds/x.xml", now()).unwrap()
    }

    #[test]
    fn the_served_sample_feeds_carry_no_dates() {
        // `gleaner brief` only shows recent items, so the feeds served for the manual walk-through
        // (`tests/fixtures/feeds`) are undated on purpose: undated items count as fetched now
        // and the walk-through works whatever day it is run. Dated copies live in `dated/`.
        for name in ["tech.xml", "security.xml", "world.xml"] {
            let path = format!("{}/tests/fixtures/feeds/{name}", env!("CARGO_MANIFEST_DIR"));
            let feed = parse_feed_at(
                &std::fs::read(path).unwrap(),
                "https://a.example/x.xml",
                now(),
            )
            .unwrap();
            assert!(!feed.items.is_empty(), "{name}");
            assert!(
                feed.items.iter().all(|item| item.published_at.is_none()),
                "{name} must stay undated"
            );
        }
    }

    #[test]
    fn rss_items_become_plain_text() {
        let feed = parse("tech.xml");
        assert_eq!(feed.title.as_deref(), Some("Tech Weekly"));
        assert_eq!(feed.site_url.as_deref(), Some("https://tech.example/"));
        assert_eq!(feed.items.len(), 3);

        let first = &feed.items[0];
        assert_eq!(first.title, "Rust 2.0 released");
        assert_eq!(first.url.as_deref(), Some("https://tech.example/rust-2"));
        assert_eq!(first.guid, "tech-1");
        assert_eq!(first.author.as_deref(), Some("Ada"));
        assert!(
            first.excerpt.starts_with("The new edition ships"),
            "{}",
            first.excerpt
        );
        assert!(!first.excerpt.contains('<'), "{}", first.excerpt);
        assert_eq!(first.published_at.as_deref(), Some("2026-11-24T08:00:00Z"));
    }

    #[test]
    fn hostile_markup_never_survives() {
        let feed = parse("tech.xml");
        let hostile = &feed.items[1];
        assert_eq!(hostile.title, "Alert");
        assert!(!hostile.excerpt.contains("script"), "{}", hostile.excerpt);
        assert!(!hostile.excerpt.contains("onerror"), "{}", hostile.excerpt);
        // A javascript: link is dropped, not stored.
        assert_eq!(hostile.url, None);
    }

    #[test]
    fn atom_feeds_resolve_relative_links_and_clamp_future_dates() {
        let feed = parse("security.xml");
        assert_eq!(feed.title.as_deref(), Some("Security Notes"));
        let item = &feed.items[0];
        assert_eq!(
            item.url.as_deref(),
            Some("https://example.com/feeds/posts/1")
        );
        assert_eq!(item.published_at.as_deref(), Some("2026-11-25T12:00:00Z"));
        assert_eq!(feed.items[1].title, "Patch Tuesday & friends");
    }

    #[test]
    fn entries_without_a_title_are_dropped_and_missing_ids_are_derived() {
        let xml = r#"<rss version="2.0"><channel><title>T</title>
            <item><link>https://a.example/1</link><description>no title</description></item>
            <item><title>Has no guid</title><link>https://a.example/2</link></item>
            </channel></rss>"#;
        let feed = parse_feed_at(xml.as_bytes(), "https://a.example/rss", now()).unwrap();
        assert_eq!(feed.items.len(), 1);
        assert!(!feed.items[0].guid.is_empty());
    }

    #[test]
    fn long_ids_are_digested() {
        let id = "x".repeat(MAX_GUID_BYTES + 1);
        let guid = guid_of(&id, None, "t");
        assert!(guid.starts_with("sha256:") && guid.len() < 80, "{guid}");
        assert_eq!(guid_of("  abc ", None, "t"), "abc");
    }

    #[test]
    fn a_document_that_is_not_a_feed_is_an_error() {
        let error = parse_feed_at(b"<html><body>hi</body></html>", "https://a.example/", now());
        assert!(matches!(error, Err(Error::Parse(_))));
    }

    #[test]
    fn normalize_text_makes_one_clean_line() {
        assert_eq!(normalize_text(" a \n\t b\u{1b}[0m \u{0}c ", 50), "a b[0m c");
        assert_eq!(normalize_text("héllo wörld", 5), "héll…");
        assert_eq!(normalize_text("short", 5), "short");
    }
}
