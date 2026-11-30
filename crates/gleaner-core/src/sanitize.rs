//! HTML sanitization for untrusted mail and feed content.
//!
//! Every piece of mail or feed HTML goes through [`sanitize_html`] before it is stored for
//! display or rendered. Titles and other single-line fields use [`html_to_text`] and are then
//! escaped by the template engine.

use std::collections::HashSet;

use ammonia::{Builder, UrlRelative};

/// Width used when flattening HTML to text. Wide enough that lines are rarely wrapped.
const TEXT_WIDTH: usize = 10_000;

/// Sanitizes untrusted HTML into a safe fragment.
///
/// Scripts, styles, event handlers, forms and embedded objects are removed. Images are
/// removed entirely so nothing is fetched from remote hosts when the page is viewed. Links
/// keep `http`, `https` and `mailto` targets only and carry `rel="noopener noreferrer nofollow"`.
pub fn sanitize_html(html: &str) -> String {
    let schemes: HashSet<&str> = HashSet::from(["http", "https", "mailto"]);
    Builder::default()
        .rm_tags(["img"])
        .url_schemes(schemes)
        .url_relative(UrlRelative::Deny)
        .link_rel(Some("noopener noreferrer nofollow"))
        .strip_comments(true)
        .clean(html)
        .to_string()
}

/// Flattens HTML to plain text (no markup, no link decorations, no script or style content).
///
/// The result is *not* HTML-escaped; escape it when embedding in a page.
pub fn html_to_text(html: &str) -> String {
    match html2text::config::plain_no_decorate().string_from_read(html.as_bytes(), TEXT_WIDTH) {
        Ok(text) => text.trim().to_owned(),
        Err(err) => {
            tracing::debug!(error = %err, "html to text conversion failed; falling back to tag stripping");
            strip_tags(html)
        }
    }
}

/// Last-resort tag removal: drops everything between `<` and `>`.
fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_script_and_event_handlers() {
        let out = sanitize_html(
            r#"<p onclick="steal()">Hi</p><script>alert(1)</script><style>p{}</style>"#,
        );
        assert_eq!(out, "<p>Hi</p>");
    }

    #[test]
    fn removes_remote_images_entirely() {
        let out = sanitize_html(r#"<p>a<img src="https://tracker.example/p.gif">b</p>"#);
        assert!(!out.contains("img"), "{out}");
        assert!(!out.contains("tracker.example"), "{out}");
        assert!(out.contains('a') && out.contains('b'));
    }

    #[test]
    fn removes_dangerous_link_schemes_and_adds_rel() {
        let out = sanitize_html(
            r#"<a href="javascript:alert(1)">x</a><a href="https://example.com/">ok</a><a href="/relative">r</a>"#,
        );
        assert!(!out.contains("javascript"), "{out}");
        assert!(!out.contains("/relative"), "{out}");
        assert!(out.contains(r#"href="https://example.com/""#), "{out}");
        assert!(out.contains("noopener noreferrer"), "{out}");
    }

    #[test]
    fn removes_iframes_forms_and_objects() {
        let out = sanitize_html(
            r#"<iframe src="https://evil.example"></iframe><form action="/x"><input></form><object data="x"></object>ok"#,
        );
        for forbidden in ["iframe", "form", "input", "object", "evil.example"] {
            assert!(!out.contains(forbidden), "{forbidden} survived: {out}");
        }
        assert!(out.contains("ok"));
    }

    #[test]
    fn html_to_text_drops_markup_and_scripts() {
        let text = html_to_text("<h1>Title &amp; more</h1><script>alert(1)</script><p>Body</p>");
        assert!(text.contains("Title & more"), "{text}");
        assert!(text.contains("Body"), "{text}");
        assert!(!text.contains("alert"), "{text}");
        assert!(!text.contains('<'), "{text}");
    }

    #[test]
    fn strip_tags_fallback_removes_markup() {
        assert_eq!(strip_tags("<b>bold</b> text"), "bold text");
    }
}
