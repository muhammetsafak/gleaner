//! OPML subscription lists.
//!
//! [`parse_opml`] flattens a (possibly nested) outline tree into the list of feed URLs it
//! names. Folders are ignored, commented-out outlines are skipped, and entries whose URL is
//! not `http(s)` are counted as skipped rather than failing the whole import.

use std::collections::HashSet;

use crate::parse::normalize_text;
use crate::{Error, Result};

/// Largest OPML document accepted, in bytes.
pub const MAX_OPML_BYTES: usize = 5 * 1024 * 1024;

/// Deepest outline nesting accepted. Real lists nest two or three levels; the XML parser
/// recurses per level, so an adversarial file must be refused before it is parsed.
const MAX_DEPTH: usize = 32;

/// One feed named by an OPML file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpmlFeed {
    pub url: String,
    pub title: Option<String>,
}

/// The feeds found in a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpmlImport {
    /// Distinct feeds in document order.
    pub feeds: Vec<OpmlFeed>,
    /// Outlines that named a feed but were refused: bad or non-http(s) URL, or a duplicate.
    pub skipped: usize,
}

/// Parses an OPML document.
pub fn parse_opml(xml: &str) -> Result<OpmlImport> {
    if xml.len() > MAX_OPML_BYTES {
        return Err(Error::Opml(format!(
            "the file is larger than {} MiB",
            MAX_OPML_BYTES / (1024 * 1024)
        )));
    }
    if nesting_depth(xml) > MAX_DEPTH {
        return Err(Error::Opml(format!(
            "elements are nested more than {MAX_DEPTH} levels deep"
        )));
    }
    let document = ::opml::OPML::from_str(xml)
        .map_err(|error| Error::Opml(format!("not a readable OPML document ({error})")))?;

    let mut import = OpmlImport::default();
    let mut seen = HashSet::new();
    let mut stack: Vec<&::opml::Outline> = document.body.outlines.iter().rev().collect();
    while let Some(outline) = stack.pop() {
        if outline.is_comment == Some(true) {
            continue;
        }
        stack.extend(outline.outlines.iter().rev());
        let Some(raw_url) = outline
            .xml_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            continue;
        };
        match crate::fetch::validate_feed_url(raw_url) {
            Ok(url) if seen.insert(url.clone()) => {
                let title = outline
                    .title
                    .as_deref()
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or(&outline.text);
                let title = normalize_text(title, 200);
                import.feeds.push(OpmlFeed {
                    url,
                    title: (!title.is_empty()).then_some(title),
                });
            }
            Ok(_) | Err(_) => import.skipped += 1,
        }
    }
    Ok(import)
}

/// Deepest element nesting, counted without building a tree.
fn nesting_depth(xml: &str) -> usize {
    let bytes = xml.as_bytes();
    let (mut depth, mut deepest, mut at) = (0usize, 0usize, 0usize);
    while let Some(offset) = xml[at..].find('<') {
        let start = at + offset;
        let rest = &xml[start..];
        if rest.starts_with("<!--") {
            at = rest.find("-->").map_or(bytes.len(), |end| start + end + 3);
        } else if rest.starts_with("<![CDATA[") {
            at = rest.find("]]>").map_or(bytes.len(), |end| start + end + 3);
        } else if rest.starts_with("<?") || rest.starts_with("<!") {
            at = rest.find('>').map_or(bytes.len(), |end| start + end + 1);
        } else {
            let end = tag_end(xml, start);
            let tag = &xml[start..end];
            if tag.starts_with("</") {
                depth = depth.saturating_sub(1);
            } else if !tag.ends_with("/>") {
                depth += 1;
                deepest = deepest.max(depth);
            }
            at = end;
        }
        if at >= bytes.len() {
            break;
        }
    }
    deepest
}

/// Index just past the `>` that closes the tag opening at `start`. A `>` inside a quoted
/// attribute value does not close it, so `text="a > b"` and `x="/>"` are read the way an XML
/// parser reads them.
fn tag_end(xml: &str, start: usize) -> usize {
    let mut quote = None;
    for (offset, byte) in xml.as_bytes()[start..].iter().enumerate() {
        match (quote, byte) {
            (None, b'"' | b'\'') => quote = Some(*byte),
            (Some(open), close) if open == *close => quote = None,
            (None, b'>') => return start + offset + 1,
            _ => {}
        }
    }
    xml.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../tests/fixtures/sample.opml");

    #[test]
    fn nested_folders_are_flattened_in_document_order() {
        let import = parse_opml(SAMPLE).unwrap();
        let urls: Vec<_> = import.feeds.iter().map(|feed| feed.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "http://127.0.0.1:18080/feeds/tech.xml",
                "http://127.0.0.1:18080/feeds/security.xml",
                "http://127.0.0.1:18080/feeds/world.xml",
            ]
        );
        assert_eq!(import.feeds[0].title.as_deref(), Some("Tech Weekly"));
        assert_eq!(import.skipped, 0);
    }

    #[test]
    fn bad_duplicate_and_commented_outlines_are_skipped() {
        let xml = r#"<?xml version="1.0"?>
            <opml version="2.0"><head/><body>
              <outline text="Folder">
                <outline text="A" xmlUrl="https://a.example/feed.xml"/>
                <outline text="A again" xmlUrl="https://a.example/feed.xml#top"/>
                <outline text="Script" xmlUrl="javascript:alert(1)"/>
                <outline text="File" xmlUrl="file:///etc/passwd"/>
                <outline text="Junk" xmlUrl="not a url"/>
                <outline text="Off" isComment="true" xmlUrl="https://off.example/feed.xml"/>
                <outline text="No url"/>
              </outline>
              <outline text="B" title="B title" xmlUrl="https://b.example/rss"/>
            </body></opml>"#;
        let import = parse_opml(xml).unwrap();
        let urls: Vec<_> = import.feeds.iter().map(|feed| feed.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://a.example/feed.xml", "https://b.example/rss"]
        );
        assert_eq!(import.feeds[1].title.as_deref(), Some("B title"));
        assert_eq!(import.skipped, 4);
    }

    #[test]
    fn titles_are_flattened_to_single_line_text() {
        let xml = "<opml version=\"1.0\"><head/><body>\
            <outline text=\"Line&#10;one&#9;  two\" xmlUrl=\"https://a.example/f\"/></body></opml>";
        let import = parse_opml(xml).unwrap();
        assert_eq!(import.feeds[0].title.as_deref(), Some("Line one two"));
    }

    #[test]
    fn garbage_and_empty_documents_are_errors() {
        assert!(matches!(parse_opml("hello"), Err(Error::Opml(_))));
        let empty = r#"<opml version="2.0"><head/><body></body></opml>"#;
        assert!(matches!(parse_opml(empty), Err(Error::Opml(_))));
    }

    #[test]
    fn deeply_nested_documents_are_refused_before_parsing() {
        let depth = 5_000;
        let xml = format!(
            "<opml version=\"2.0\"><body>{}{}</body></opml>",
            "<outline text=\"x\">".repeat(depth),
            "</outline>".repeat(depth)
        );
        let error = parse_opml(&xml).unwrap_err().to_string();
        assert!(error.contains("nested"), "{error}");
    }

    #[test]
    fn oversized_documents_are_refused() {
        let xml = " ".repeat(MAX_OPML_BYTES + 1);
        assert!(matches!(parse_opml(&xml), Err(Error::Opml(_))));
    }

    #[test]
    fn a_closing_bracket_inside_an_attribute_does_not_end_the_tag() {
        // Legitimate: 40 titles with `>` in them are still only two levels deep.
        let outlines =
            r#"<outline text="News > Tech" xmlUrl="https://x.example/feed"/>"#.repeat(40);
        let xml = format!(r#"<opml version="2.0"><body>{outlines}</body></opml>"#);
        assert_eq!(nesting_depth(&xml), 2);
        assert_eq!(parse_opml(&xml).unwrap().feeds.len(), 1);

        // Hostile: `x="/>"` hides the opening from a naive scanner.
        let depth = 100;
        let xml = format!(
            r#"<opml version="2.0"><body>{}{}</body></opml>"#,
            r#"<outline x="/>">"#.repeat(depth),
            "</outline>".repeat(depth)
        );
        assert_eq!(nesting_depth(&xml), depth + 2);
        assert!(parse_opml(&xml).is_err());
    }

    #[test]
    fn nesting_depth_ignores_comments_cdata_and_self_closing_tags() {
        let xml = "<a><!-- <b><b><b> --><c/><d><![CDATA[<e><e>]]></d></a>";
        assert_eq!(nesting_depth(xml), 2);
    }
}
