//! Turns raw RFC 5322 messages into the compact form Gleaner stores.
//!
//! Message content is untrusted. Only plain text leaves this module: HTML bodies are
//! flattened with [`gleaner_core::sanitize::html_to_text`], control characters are dropped, and
//! every field has a size cap.

use gleaner_core::sanitize::html_to_text;
use mail_parser::{Message, MessageParser, PartKind};

/// Longest subject kept, in characters.
const MAX_SUBJECT_CHARS: usize = 500;
/// Most recipients kept per header.
const MAX_RECIPIENTS: usize = 50;
/// Most `References` ids kept (the newest ones).
const MAX_REFERENCES: usize = 20;
/// HTML source is read up to this many times the body limit before it is flattened.
const HTML_SOURCE_FACTOR: usize = 4;

/// A parsed message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedMessage {
    /// `Message-ID` header value without angle brackets.
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    /// Ids from the `References` header, oldest first.
    pub references: Vec<String>,
    /// Single-line subject, empty when absent.
    pub subject: String,
    pub from_name: Option<String>,
    /// Sender address, lowercase; empty when the message has no usable `From`.
    pub from_addr: String,
    pub to_addrs: Vec<String>,
    pub cc_addrs: Vec<String>,
    /// `Date` header converted to UTC, RFC 3339.
    pub sent_at: Option<String>,
    /// Plain-text body, at most `max_body_bytes` bytes.
    pub body_text: String,
    /// The body was cut at `max_body_bytes` (or the message was too large to fetch fully).
    pub body_truncated: bool,
}

/// Parses `raw` and keeps at most `max_body_bytes` bytes of body text.
///
/// Returns `None` when `raw` is not a message at all (no header block).
pub fn parse_message(raw: &[u8], max_body_bytes: usize) -> Option<ParsedMessage> {
    let message = MessageParser::default().parse(raw)?;
    let (body_text, body_truncated) = extract_body(&message, max_body_bytes);

    let from = message.from().and_then(|list| list.first());
    Some(ParsedMessage {
        message_id: message
            .message_id()
            .map(clean_id)
            .filter(|id| !id.is_empty()),
        in_reply_to: message
            .in_reply_to()
            .and_then(|list| list.first().map(clean_id))
            .filter(|id| !id.is_empty()),
        references: message
            .references()
            .map(|list| {
                let ids: Vec<String> = list
                    .iter()
                    .map(clean_id)
                    .filter(|id| !id.is_empty())
                    .collect();
                let skip = ids.len().saturating_sub(MAX_REFERENCES);
                ids.into_iter().skip(skip).collect()
            })
            .unwrap_or_default(),
        subject: message
            .subject()
            .map(single_line)
            .map(|s| truncate_chars(&s, MAX_SUBJECT_CHARS))
            .unwrap_or_default(),
        from_name: from
            .and_then(|mailbox| mailbox.name())
            .map(single_line)
            .filter(|name| !name.is_empty()),
        from_addr: from
            .and_then(|mailbox| mailbox.address())
            .map(normalize_address)
            .unwrap_or_default(),
        to_addrs: addresses(message.to()),
        cc_addrs: addresses(message.cc()),
        sent_at: message
            .date()
            .and_then(|date| chrono::DateTime::from_timestamp(date.to_timestamp(), 0))
            .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        body_text,
        body_truncated,
    })
}

/// Parses a header-only fetch of a message that was too large to download.
pub fn parse_headers_only(raw: &[u8], max_body_bytes: usize) -> Option<ParsedMessage> {
    let mut parsed = parse_message(raw, max_body_bytes)?;
    parsed.body_text.clear();
    parsed.body_truncated = true;
    Some(parsed)
}

fn extract_body(message: &Message<'_>, max_body_bytes: usize) -> (String, bool) {
    let mut text = String::new();
    let mut truncated = false;

    for part in message.text_body() {
        if text.len() > max_body_bytes {
            truncated = true;
            break;
        }
        let chunk = if matches!(part.kind(), PartKind::Html) {
            let limit = max_body_bytes.saturating_mul(HTML_SOURCE_FACTOR);
            if part.decoded_len() > limit {
                truncated = true;
            }
            part.text_prefix_bytes(limit)
                .map(|html| html_to_text(&html))
        } else {
            // One byte more than needed tells whether the body was cut.
            part.text_prefix_bytes(max_body_bytes.saturating_add(1))
                .map(|plain| plain.into_owned())
        };
        let Some(chunk) = chunk else { continue };
        let chunk = clean_body(&chunk);
        if chunk.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&chunk);
    }

    if text.len() > max_body_bytes {
        let end = text.floor_char_boundary(max_body_bytes);
        text.truncate(end);
        truncated = true;
    }
    (text.trim().to_owned(), truncated)
}

/// Normalizes line endings and drops control characters other than newline and tab.
fn clean_body(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Collapses all whitespace (including line breaks) to single spaces and drops controls.
fn single_line(value: &str) -> String {
    value
        .split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn clean_id(id: &str) -> String {
    id.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .take(998)
        .collect()
}

/// Lowercases an address and strips anything that could break a pattern match.
pub fn normalize_address(address: &str) -> String {
    address
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

fn addresses(list: Option<mail_parser::AddressList<'_>>) -> Vec<String> {
    list.map(|list| {
        list.mailboxes()
            .filter_map(|mailbox| mailbox.address())
            .map(normalize_address)
            .filter(|address| !address.is_empty())
            .take(MAX_RECIPIENTS)
            .collect()
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &[u8] = b"From: Alice Example <Alice@Example.COM>\r\n\
To: Bob <bob@example.com>, carol@example.com\r\n\
Cc: dave@example.com\r\n\
Subject: Quarterly\r\n report\r\n\
Date: Tue, 25 Nov 2026 10:30:00 +0300\r\n\
Message-ID: <abc123@example.com>\r\n\
In-Reply-To: <parent@example.com>\r\n\
References: <root@example.com> <parent@example.com>\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hello Bob,\r\nthe numbers are attached.\r\n";

    #[test]
    fn parses_headers_and_plain_body() {
        let parsed = parse_message(PLAIN, 1024).expect("parsed");

        assert_eq!(parsed.message_id.as_deref(), Some("abc123@example.com"));
        assert_eq!(parsed.in_reply_to.as_deref(), Some("parent@example.com"));
        assert_eq!(
            parsed.references,
            ["root@example.com", "parent@example.com"]
        );
        assert_eq!(parsed.subject, "Quarterly report");
        assert_eq!(parsed.from_name.as_deref(), Some("Alice Example"));
        assert_eq!(parsed.from_addr, "alice@example.com");
        assert_eq!(parsed.to_addrs, ["bob@example.com", "carol@example.com"]);
        assert_eq!(parsed.cc_addrs, ["dave@example.com"]);
        assert_eq!(parsed.sent_at.as_deref(), Some("2026-11-25T07:30:00Z"));
        assert_eq!(parsed.body_text, "Hello Bob,\nthe numbers are attached.");
        assert!(!parsed.body_truncated);
    }

    #[test]
    fn html_only_body_is_flattened_to_text_without_script_content() {
        let raw = b"From: a@example.com\r\n\
Subject: Promo\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<html><body><script>alert(1)</script><p>Big <b>sale</b> today</p>\
<img src=\"https://tracker.example/p.gif\"></body></html>";

        let parsed = parse_message(raw, 1024).expect("parsed");

        assert!(
            parsed.body_text.contains("Big sale today"),
            "{:?}",
            parsed.body_text
        );
        assert!(
            !parsed.body_text.contains("alert"),
            "{:?}",
            parsed.body_text
        );
        assert!(!parsed.body_text.contains('<'), "{:?}", parsed.body_text);
        assert!(
            !parsed.body_text.contains("tracker"),
            "{:?}",
            parsed.body_text
        );
    }

    #[test]
    fn multipart_alternative_prefers_the_plain_part() {
        let raw = b"From: a@example.com\r\n\
Subject: Both\r\n\
Content-Type: multipart/alternative; boundary=\"b1\"\r\n\
\r\n\
--b1\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
plain version\r\n\
--b1\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<p>html version</p>\r\n\
--b1--\r\n";

        let parsed = parse_message(raw, 1024).expect("parsed");
        assert_eq!(parsed.body_text, "plain version");
    }

    #[test]
    fn body_is_cut_at_the_limit_on_a_char_boundary() {
        let body = "ç".repeat(400); // 2 bytes per char
        let raw = format!(
            "From: a@example.com\r\nSubject: Long\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}"
        );

        let parsed = parse_message(raw.as_bytes(), 101).expect("parsed");

        assert!(parsed.body_truncated);
        assert!(parsed.body_text.len() <= 101, "{}", parsed.body_text.len());
        assert!(parsed.body_text.chars().all(|c| c == 'ç'));
    }

    #[test]
    fn a_body_exactly_at_the_limit_is_not_flagged_truncated() {
        let raw =
            b"From: a@example.com\r\nSubject: S\r\nContent-Type: text/plain\r\n\r\n0123456789";
        let parsed = parse_message(raw, 10).expect("parsed");
        assert_eq!(parsed.body_text, "0123456789");
        assert!(!parsed.body_truncated);
    }

    #[test]
    fn encoded_headers_and_charsets_are_decoded() {
        let raw = b"From: =?UTF-8?Q?Jos=C3=A9?= <jose@example.com>\r\n\
Subject: =?UTF-8?B?w5xyw7xuIGfDvG5jZWxsZW1l?=\r\n\
Content-Type: text/plain; charset=iso-8859-9\r\n\
Content-Transfer-Encoding: quoted-printable\r\n\
\r\n\
G=FCn=FCn haberi\r\n";

        let parsed = parse_message(raw, 1024).expect("parsed");

        assert_eq!(parsed.from_name.as_deref(), Some("José"));
        assert_eq!(parsed.subject, "Ürün güncelleme");
        assert_eq!(parsed.body_text, "Günün haberi");
    }

    #[test]
    fn control_characters_and_header_injection_attempts_are_neutralized() {
        let raw = b"From: \"Eve\x00 <evil@x.com>\" <eve@example.com>\r\n\
Subject: Hi\x07there\r\n\
Content-Type: text/plain\r\n\
\r\n\
line\x00one\x1b[31m\r\nline two\r\n";

        let parsed = parse_message(raw, 1024).expect("parsed");

        assert!(
            !parsed.subject.chars().any(char::is_control),
            "{:?}",
            parsed.subject
        );
        assert!(!parsed.body_text.contains('\0'));
        assert!(!parsed.body_text.contains('\x1b'));
        assert_eq!(parsed.from_addr, "eve@example.com");
    }

    #[test]
    fn missing_headers_give_empty_defaults() {
        let parsed = parse_message(b"Subject: only a subject\r\n\r\nbody", 1024).expect("parsed");
        assert_eq!(parsed.from_addr, "");
        assert_eq!(parsed.message_id, None);
        assert!(parsed.to_addrs.is_empty());
        assert_eq!(parsed.sent_at, None);
    }

    #[test]
    fn header_only_parse_marks_the_body_truncated() {
        let parsed = parse_headers_only(b"From: a@example.com\r\nSubject: Big\r\n\r\n", 1024)
            .expect("parsed");
        assert_eq!(parsed.subject, "Big");
        assert!(parsed.body_text.is_empty());
        assert!(parsed.body_truncated);
    }

    #[test]
    fn subject_is_capped() {
        let raw = format!(
            "From: a@example.com\r\nSubject: {}\r\n\r\nx",
            "s".repeat(2000)
        );
        let parsed = parse_message(raw.as_bytes(), 1024).expect("parsed");
        assert_eq!(parsed.subject.chars().count(), MAX_SUBJECT_CHARS);
    }
}
