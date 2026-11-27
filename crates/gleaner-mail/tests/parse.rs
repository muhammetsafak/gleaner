//! Parse fixtures: real-world-shaped messages through the public parser.

use gleaner_mail::parse::{ParsedMessage, parse_message};

const MAX_BODY: usize = 64 * 1024;

fn parse(raw: &[u8]) -> ParsedMessage {
    parse_message(raw, MAX_BODY).expect("fixture parses")
}

#[test]
fn turkish_plain_text_with_encoded_subject() {
    let m = parse(include_bytes!("fixtures/turkish_plain.eml"));

    assert_eq!(m.subject, "Randevu onayı");
    assert_eq!(m.from_name.as_deref(), Some("Dr. Zeynep Kaya"));
    assert_eq!(m.from_addr, "zeynep.kaya@hospital.example");
    assert_eq!(m.message_id.as_deref(), Some("rdv-1@hospital.example"));
    assert_eq!(m.sent_at.as_deref(), Some("2026-11-26T05:15:00Z"));
    assert_eq!(
        m.body_text,
        "Merhaba,\nYarınki randevunuz saat 10:00 için onaylandı."
    );
    assert!(!m.body_truncated);
}

#[test]
fn html_only_message_becomes_safe_plain_text() {
    let m = parse(include_bytes!("fixtures/html_only_hostile.eml"));

    assert_eq!(m.subject, "Flash sale");
    assert!(
        m.body_text.contains("Everything is 50% off today only."),
        "{:?}",
        m.body_text
    );
    for forbidden in [
        "<",
        ">",
        "fetch(",
        "evil.example",
        "steal",
        "tracker.example",
        "color:red",
    ] {
        assert!(
            !m.body_text.contains(forbidden),
            "{forbidden:?} leaked into {:?}",
            m.body_text
        );
    }
}

#[test]
fn multipart_with_attachment_keeps_the_text_and_ignores_the_attachment() {
    let m = parse(include_bytes!("fixtures/multipart_with_attachment.eml"));

    assert_eq!(m.body_text, "All 120 tests passed.");
    assert_eq!(m.in_reply_to.as_deref(), Some("build-41@example.com"));
    assert_eq!(
        m.references,
        ["build-40@example.com", "build-41@example.com"]
    );
    assert_eq!(m.to_addrs, ["team@example.com"]);
}

#[test]
fn legacy_charset_with_quoted_printable() {
    let m = parse(include_bytes!("fixtures/latin5_quoted_printable.eml"));

    assert_eq!(m.from_name.as_deref(), Some("Gülüş"));
    assert_eq!(m.subject, "İşte haber");
    assert_eq!(m.body_text, "Günaydın İşte haber: ııı.");
    assert_eq!(m.sent_at.as_deref(), Some("2026-11-27T05:00:00Z"));
}

#[test]
fn input_without_headers_is_not_a_message() {
    // Either rejected outright or parsed as an empty shell; it must never panic and never
    // produce a sender.
    if let Some(m) = parse_message(include_bytes!("fixtures/not_a_message.eml"), MAX_BODY) {
        assert_eq!(m.from_addr, "");
        assert_eq!(m.message_id, None);
    }
}

#[test]
fn body_limit_applies_to_every_fixture() {
    for raw in [
        &include_bytes!("fixtures/turkish_plain.eml")[..],
        include_bytes!("fixtures/html_only_hostile.eml"),
        include_bytes!("fixtures/multipart_with_attachment.eml"),
        include_bytes!("fixtures/latin5_quoted_printable.eml"),
    ] {
        let m = parse_message(raw, 16).expect("parses");
        assert!(m.body_text.len() <= 16, "{:?}", m.body_text);
    }
}

#[test]
fn garbage_input_does_not_panic() {
    for raw in [
        &b""[..],
        b"\xff\xfe\x00\x01",
        b"From: \r\n\r\n",
        b"Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\n--x",
        &[b'a'; 100_000][..],
    ] {
        let _ = parse_message(raw, MAX_BODY);
    }
}
