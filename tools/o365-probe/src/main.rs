//! o365-probe: answers one question before Gleaner invests in Outlook support — does this
//! Office 365 tenant allow *my own* Entra app to read mail over IMAP with OAuth (XOAUTH2)?
//!
//! Flow: OAuth device code -> access token -> XOAUTH2 login on outlook.office365.com:993 ->
//! `STATUS INBOX (MESSAGES)`. The token only lives in memory and is never printed or stored.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use rustls_platform_verifier::BuilderVerifierExt;
use serde_json::Value;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

const SCOPE: &str = "https://outlook.office.com/IMAP.AccessAsUser.All offline_access";
const IMAP_HOST: &str = "outlook.office365.com";
const IMAP_PORT: u16 = 993;
const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const NET_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_LINE_BYTES: u64 = 64 * 1024;

const USAGE: &str = "\
o365-probe: Outlook / Office 365 IMAP OAuth izin testi

Kullanım:
  o365-probe --client-id <APP_ID> --tenant <TENANT_ID|ALAN_ADI> [--user <MAIL_ADRESİ>]

  --client-id  Entra uygulama kaydının Application (client) ID değeri
               (ya da O365_PROBE_CLIENT_ID ortam değişkeni)
  --tenant     Directory (tenant) ID ya da alan adı; tek-tenant uygulama için
               zorunlu (ya da O365_PROBE_TENANT)
  --user       XOAUTH2 için posta adresi; verilmezse token içindeki kullanıcı
               adı (upn) kullanılır

Token diske yazılmaz ve ekrana basılmaz. Ayrıntılar için README.md.";

struct Args {
    client_id: String,
    tenant: String,
    user: Option<String>,
}

/// A failed probe step: an optional AADSTS code, what it means, and follow-up hints.
struct ProbeError {
    code: Option<String>,
    summary: String,
    hints: Vec<String>,
}

impl ProbeError {
    fn plain(summary: impl Into<String>) -> Self {
        Self {
            code: None,
            summary: summary.into(),
            hints: Vec::new(),
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hints.push(hint.into());
        self
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1), |k| std::env::var(k).ok()) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("Hata: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    match run(&args) {
        Ok(count) => {
            match count {
                Some(count) => println!("\nSONUÇ: izin var — INBOX'ta {count} mesaj."),
                None => println!(
                    "\nSONUÇ: izin var — IMAP girişi başarılı (INBOX mesaj sayısı okunamadı)."
                ),
            }
            println!(
                "Bu tenant, kendi Entra uygulamanla IMAP OAuth (XOAUTH2) erişimine izin veriyor."
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            match &err.code {
                Some(code) => println!("\nSONUÇ: {code} — {}", err.summary),
                None => println!("\nSONUÇ: başarısız — {}", err.summary),
            }
            for hint in &err.hints {
                println!("  - {hint}");
            }
            ExitCode::FAILURE
        }
    }
}

fn parse_args(
    mut argv: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<Args>, String> {
    let mut client_id = env("O365_PROBE_CLIENT_ID");
    let mut tenant = env("O365_PROBE_TENANT");
    let mut user = None;
    while let Some(arg) = argv.next() {
        let mut value_for = |name: &str| {
            argv.next()
                .ok_or_else(|| format!("{name} için bir değer gerekli"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--client-id" => client_id = Some(value_for("--client-id")?),
            "--tenant" => tenant = Some(value_for("--tenant")?),
            "--user" => user = Some(value_for("--user")?),
            other => return Err(format!("tanınmayan argüman: {other}")),
        }
    }
    let client_id = client_id
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or("--client-id (ya da O365_PROBE_CLIENT_ID) gerekli")?;
    // Required: a single-tenant app registration fails with AADSTS50194 on /organizations.
    let tenant = tenant
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or("--tenant (ya da O365_PROBE_TENANT) gerekli: Entra'daki Directory (tenant) ID")?;
    if !is_safe_path_segment(&tenant) {
        return Err("--tenant yalnızca harf, rakam, '-' ve '.' içerebilir".into());
    }
    let user = user.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    Ok(Some(Args {
        client_id,
        tenant,
        user,
    }))
}

/// The tenant goes into a URL path as a single segment: refuse separators and the `.`/`..`
/// dot-segments that URL normalisation would collapse.
fn is_safe_path_segment(s: &str) -> bool {
    s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// `Some(n)` is the INBOX message count; `None` means login worked but the count was unreadable.
fn run(args: &Args) -> Result<Option<u64>, ProbeError> {
    let agent = http_agent();
    let token = acquire_token(&agent, args)?;
    let user = match &args.user {
        Some(user) => user.clone(),
        None => username_from_token(&token).ok_or_else(|| {
            ProbeError::plain("token içinden kullanıcı adı okunamadı")
                .with_hint("Posta adresini --user ile ver.")
        })?,
    };
    println!("\nIMAP girişi deneniyor: {user} @ {IMAP_HOST}:{IMAP_PORT}");
    imap_inbox_count(&user, &token)
}

// ---------------------------------------------------------------------------------------------
// OAuth device code flow
// ---------------------------------------------------------------------------------------------

fn http_agent() -> ureq::Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        // AADSTS errors arrive as HTTP 400 with a JSON body; we want to read that body.
        .http_status_as_error(false)
        .timeout_global(Some(NET_TIMEOUT))
        .tls_config(tls)
        .build()
        .into()
}

struct HttpReply {
    status: u16,
    body: Value,
}

fn post_form(
    agent: &ureq::Agent,
    url: &str,
    form: &[(&str, &str)],
) -> Result<HttpReply, ProbeError> {
    let mut response = agent
        .post(url)
        .send_form(form.iter().copied())
        .map_err(|e| {
            ProbeError::plain(format!("Microsoft kimlik sunucusuna bağlanılamadı: {e}"))
        })?;
    let status = response.status().as_u16();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| ProbeError::plain(format!("sunucu yanıtı okunamadı: {e}")))?;
    let body = serde_json::from_str(&text).map_err(|_| {
        ProbeError::plain(format!(
            "sunucu JSON olmayan bir yanıt döndürdü (HTTP {status}); araya bir proxy girmiş olabilir"
        ))
    })?;
    Ok(HttpReply { status, body })
}

fn acquire_token(agent: &ureq::Agent, args: &Args) -> Result<String, ProbeError> {
    let base = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0",
        args.tenant
    );

    let reply = post_form(
        agent,
        &format!("{base}/devicecode"),
        &[("client_id", &args.client_id), ("scope", SCOPE)],
    )?;
    if reply.body.get("error").is_some() || reply.status >= 400 {
        return Err(oauth_error(&reply.body, reply.status));
    }
    let device_code = str_field(&reply.body, "device_code")?;
    let user_code = str_field(&reply.body, "user_code")?;
    let verification_uri = str_field(&reply.body, "verification_uri")?;
    let expires_in = reply.body["expires_in"].as_u64().unwrap_or(900);
    let mut interval = reply.body["interval"].as_u64().unwrap_or(5).max(1);

    println!("Tarayıcıda şu adresi aç: {verification_uri}");
    println!("İstendiğinde şu kodu gir: {user_code}");
    println!("Test edeceğin posta kutusunun hesabıyla giriş yap; bekleniyor...");

    let deadline = Instant::now() + Duration::from_secs(expires_in);
    loop {
        if Instant::now() >= deadline {
            return Err(
                ProbeError::plain("cihaz kodunun süresi doldu, girişi tamamlamadın")
                    .with_hint("Aracı yeniden çalıştır ve kodu süre dolmadan gir."),
            );
        }
        sleep(Duration::from_secs(interval));

        let reply = post_form(
            agent,
            &format!("{base}/token"),
            &[
                ("grant_type", DEVICE_CODE_GRANT),
                ("client_id", &args.client_id),
                ("device_code", &device_code),
            ],
        )?;
        match reply.body.get("error").and_then(Value::as_str) {
            None if reply.status < 400 => return str_field(&reply.body, "access_token"),
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            _ => return Err(oauth_error(&reply.body, reply.status)),
        }
    }
}

fn str_field(body: &Value, name: &str) -> Result<String, ProbeError> {
    body.get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ProbeError::plain(format!("sunucu yanıtında '{name}' alanı yok")))
}

fn oauth_error(body: &Value, status: u16) -> ProbeError {
    let error = body
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let description = body
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let code = extract_aadsts(description).or_else(|| {
        body.get("error_codes")
            .and_then(Value::as_array)
            .and_then(|codes| codes.first())
            .and_then(Value::as_u64)
            .map(|n| format!("AADSTS{n}"))
    });

    let (summary, hints) = match code.as_deref().and_then(explain_aadsts) {
        Some((summary, hints)) => (summary.to_owned(), hints),
        None => (
            format!("OAuth hatası '{error}' (HTTP {status})"),
            vec![
                "Kodu Microsoft'un hata arama sayfasında ara: https://login.microsoftonline.com/error"
                    .to_owned(),
            ],
        ),
    };
    let mut err = ProbeError {
        code,
        summary,
        hints,
    };
    // First line of the server's description only (the rest is trace/correlation ids).
    if let Some(first_line) = description.lines().next().filter(|l| !l.is_empty()) {
        err.hints.push(format!("Sunucu mesajı: {first_line}"));
    }
    err
}

/// Pulls `AADSTS<digits>` out of an `error_description`.
fn extract_aadsts(description: &str) -> Option<String> {
    let start = description.find("AADSTS")?;
    let digits: String = description[start + "AADSTS".len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!digits.is_empty()).then(|| format!("AADSTS{digits}"))
}

fn explain_aadsts(code: &str) -> Option<(&'static str, Vec<String>)> {
    let (summary, hints): (&str, &[&str]) = match code {
        "AADSTS50194" => (
            "uygulama tek-tenant; /organizations ya da /common uç noktasıyla kullanılamaz",
            &["--tenant <Directory ID> ver (Entra > Overview > Directory (tenant) ID)."],
        ),
        "AADSTS700016" | "AADSTS700038" => (
            "uygulama bulunamadı ya da client ID geçersiz (client ID yanlış ya da farklı tenant)",
            &["--client-id ve --tenant değerlerini Entra'daki uygulama kaydıyla karşılaştır."],
        ),
        "AADSTS7000218" | "AADSTS700025" => (
            "uygulama 'public client' olarak işaretli değil",
            &["Entra > Authentication > 'Allow public client flows' = Evet yap."],
        ),
        "AADSTS65001" => (
            "kullanıcı ya da yönetici bu uygulamaya izin (consent) vermemiş",
            &[
                "API permissions'ta IMAP.AccessAsUser.All ekli mi, 'Grant admin consent' yapıldı mı kontrol et.",
            ],
        ),
        "AADSTS90094" | "AADSTS65002" | "AADSTS900941" => (
            "yönetici onayı (admin consent) gerekiyor",
            &[
                "Tenant yöneticisinden uygulama için 'Grant admin consent' iste; bu, kurumun harici uygulamaları kısıtladığı anlamına gelir.",
            ],
        ),
        "AADSTS70011" => (
            "istenen kapsam (scope) geçersiz",
            &[
                "Uygulamaya 'Office 365 Exchange Online > Delegated > IMAP.AccessAsUser.All' izninin eklendiğini doğrula.",
            ],
        ),
        "AADSTS500011" => (
            "Exchange Online kaynağı bu tenant'ta bulunamadı",
            &["Tenant'ta Exchange Online lisansı/aboneliği yok ya da kapsam adı hatalı olabilir."],
        ),
        "AADSTS53003" => (
            "Conditional Access politikası erişimi engelledi",
            &["Politika bu uygulama/cihaz/konum için erişimi kapatıyor; BT yöneticisiyle görüş."],
        ),
        "AADSTS530003" | "AADSTS50097" | "AADSTS50129" => (
            "cihaz uyumlu/kayıtlı değil (Conditional Access cihaz şartı)",
            &["Kurumsal olarak yönetilen bir cihazdan dene ya da BT yöneticisinden istisna iste."],
        ),
        "AADSTS50076" | "AADSTS50079" | "AADSTS50158" => (
            "çok faktörlü doğrulama (MFA) ya da ek doğrulama gerekli",
            &["Tarayıcıda girişi MFA ile tamamlayıp aracı yeniden dene."],
        ),
        "AADSTS50105" => (
            "kullanıcı bu uygulamaya atanmamış",
            &["Uygulama 'assignment required' ise yöneticiden kullanıcıyı atamasını iste."],
        ),
        "AADSTS65004" => (
            "kullanıcı izin ekranında reddetti",
            &["Aracı yeniden çalıştırıp izni onayla."],
        ),
        "AADSTS50020" | "AADSTS50034" => (
            "kullanıcı bu tenant'ta bulunamadı",
            &["Doğru tenant'la ve o tenant'a ait hesapla giriş yaptığından emin ol (--tenant)."],
        ),
        "AADSTS90002" | "AADSTS50059" => (
            "tenant bulunamadı",
            &["--tenant değerini (Directory ID ya da alan adı) kontrol et."],
        ),
        "AADSTS70019" | "AADSTS70020" => (
            "cihaz kodunun süresi doldu",
            &["Aracı yeniden çalıştır ve kodu süre dolmadan gir."],
        ),
        "AADSTS50000" | "AADSTS50001" | "AADSTS650052" => (
            "uygulama istenen kaynağa (Exchange Online) erişemiyor",
            &[
                "Tenant'ta Exchange Online servis ilkesi yok ya da uygulama ona erişim izni almamış.",
            ],
        ),
        _ => return None,
    };
    Some((summary, hints.iter().map(|h| (*h).to_owned()).collect()))
}

/// Reads the mailbox address from the (unverified) access token payload. This is local
/// convenience only: the server validates the token, we only need a username for XOAUTH2.
fn username_from_token(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    ["upn", "preferred_username", "unique_name", "email"]
        .iter()
        .filter_map(|k| claims.get(*k).and_then(Value::as_str))
        .find(|v| v.contains('@'))
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------------------------
// IMAP with XOAUTH2
// ---------------------------------------------------------------------------------------------

struct Imap {
    stream: BufReader<StreamOwned<ClientConnection, TcpStream>>,
}

impl Imap {
    fn connect() -> Result<Self, ProbeError> {
        let io_err = |what: &str, e: &dyn std::fmt::Display| {
            ProbeError::plain(format!("{what}: {e}")).with_hint(format!(
                "{IMAP_HOST}:{IMAP_PORT} adresine giden bağlantı engelli olabilir (güvenlik duvarı/proxy)."
            ))
        };

        let addr = (IMAP_HOST, IMAP_PORT)
            .to_socket_addrs()
            .map_err(|e| io_err("IMAP sunucusunun adresi çözülemedi", &e))?
            .next()
            .ok_or_else(|| io_err("IMAP sunucusunun adresi çözülemedi", &"adres yok"))?;
        let tcp = TcpStream::connect_timeout(&addr, NET_TIMEOUT)
            .map_err(|e| io_err("IMAP sunucusuna bağlanılamadı", &e))?;
        tcp.set_read_timeout(Some(NET_TIMEOUT))
            .and_then(|()| tcp.set_write_timeout(Some(NET_TIMEOUT)))
            .map_err(|e| io_err("soket ayarlanamadı", &e))?;

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| ProbeError::plain(format!("TLS yapılandırılamadı: {e}")))?
            .with_platform_verifier()
            .map_err(|e| ProbeError::plain(format!("TLS doğrulayıcı kurulamadı: {e}")))?
            .with_no_client_auth();
        let server_name = IMAP_HOST
            .try_into()
            .map_err(|e| ProbeError::plain(format!("geçersiz sunucu adı: {e}")))?;
        let conn = ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| ProbeError::plain(format!("TLS başlatılamadı: {e}")))?;

        let mut imap = Self {
            stream: BufReader::new(StreamOwned::new(conn, tcp)),
        };
        let greeting = imap
            .read_line()
            .map_err(|e| io_err("IMAP karşılama mesajı okunamadı", &e))?;
        if !greeting.starts_with("* OK") {
            return Err(ProbeError::plain(format!(
                "beklenmeyen IMAP karşılama mesajı: {greeting}"
            )));
        }
        Ok(imap)
    }

    fn read_line(&mut self) -> std::io::Result<String> {
        let mut buf = Vec::new();
        (&mut self.stream)
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut buf)?;
        if !buf.ends_with(b"\n") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "bağlantı kapandı ya da satır çok uzun",
            ));
        }
        Ok(String::from_utf8_lossy(&buf).trim_end().to_owned())
    }

    fn send_line(&mut self, line: &str) -> std::io::Result<()> {
        let out = self.stream.get_mut();
        out.write_all(line.as_bytes())?;
        out.write_all(b"\r\n")?;
        out.flush()
    }

    /// Sends `{tag} {command}` and collects lines until the tagged completion. When the server
    /// sends a `+` continuation (XOAUTH2 failure details) the decoded payload is recorded and
    /// an empty line is sent, which makes the server finish with a tagged NO.
    fn command(&mut self, tag: &str, command: &str) -> Result<Reply, ProbeError> {
        let io = |e: std::io::Error| ProbeError::plain(format!("IMAP bağlantısı koptu: {e}"));
        self.send_line(&format!("{tag} {command}")).map_err(io)?;
        let mut reply = Reply::default();
        let prefix = format!("{tag} ");
        loop {
            let line = self.read_line().map_err(io)?;
            if let Some(rest) = line.strip_prefix(&prefix) {
                reply.status = rest.to_owned();
                return Ok(reply);
            }
            if line == "+" || line.starts_with("+ ") {
                let payload = line[1..].trim();
                if let Ok(bytes) = STANDARD.decode(payload) {
                    reply.challenge = Some(String::from_utf8_lossy(&bytes).into_owned());
                }
                self.send_line("").map_err(io)?;
            } else {
                reply.untagged.push(line);
            }
        }
    }
}

#[derive(Default)]
struct Reply {
    untagged: Vec<String>,
    /// Decoded `+` continuation payload (the server's JSON error for a failed XOAUTH2 login).
    challenge: Option<String>,
    /// Text after the tag: `OK ...`, `NO ...` or `BAD ...`.
    status: String,
}

impl Reply {
    fn is_ok(&self) -> bool {
        self.status.starts_with("OK")
    }
}

/// Err only when the login itself fails. Once XOAUTH2 succeeded the answer to "is access
/// allowed" is yes, so an unreadable STATUS reply only costs us the message count.
fn imap_inbox_count(user: &str, access_token: &str) -> Result<Option<u64>, ProbeError> {
    let mut imap = Imap::connect()?;

    let xoauth2 = STANDARD.encode(format!("user={user}\x01auth=Bearer {access_token}\x01\x01"));
    let auth = imap.command("A1", &format!("AUTHENTICATE XOAUTH2 {xoauth2}"))?;
    if !auth.is_ok() {
        let mut err = ProbeError::plain(format!(
            "IMAP girişi reddedildi (OAuth token alındı ama Exchange IMAP girişini kabul etmedi): {}",
            auth.status
        ))
        .with_hint(
            "Posta kutusunda IMAP kapalı olabilir (Exchange: Get-CASMailbox <kullanıcı> | fl ImapEnabled).",
        )
        .with_hint(
            "Tenant genelinde IMAP/OAuth kapalı olabilir ya da uygulamanın Exchange servis ilkesi eksik olabilir.",
        )
        .with_hint(
            "--user değerinin, giriş yaptığın hesabın posta adresiyle aynı olduğunu doğrula.",
        );
        if let Some(challenge) = auth.challenge {
            err = err.with_hint(format!("Sunucunun hata ayrıntısı: {challenge}"));
        }
        return Err(err);
    }

    let count = imap
        .command("A2", "STATUS INBOX (MESSAGES)")
        .ok()
        .filter(Reply::is_ok)
        .and_then(|status| parse_messages(&status.untagged));
    // Best effort: the probe result does not depend on a clean logout.
    let _ = imap.command("A3", "LOGOUT");
    Ok(count)
}

/// Finds `MESSAGES <n>` in `* STATUS "INBOX" (MESSAGES 12)`.
fn parse_messages(untagged: &[String]) -> Option<u64> {
    untagged.iter().find_map(|line| {
        if !line.starts_with("* STATUS") {
            return None;
        }
        let rest = line.split("MESSAGES").nth(1)?;
        rest.split_whitespace()
            .next()?
            .trim_end_matches(')')
            .parse()
            .ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_aadsts_code_from_description() {
        let d = "AADSTS700016: Application with identifier 'x' was not found.\r\nTrace ID: 1";
        assert_eq!(extract_aadsts(d).as_deref(), Some("AADSTS700016"));
        assert_eq!(extract_aadsts("no code here"), None);
        assert_eq!(extract_aadsts("AADSTS: nothing"), None);
    }

    #[test]
    fn oauth_error_uses_error_codes_when_description_has_none() {
        let body = serde_json::json!({"error": "invalid_request", "error_codes": [65001]});
        let err = oauth_error(&body, 400);
        assert_eq!(err.code.as_deref(), Some("AADSTS65001"));
        assert!(err.summary.contains("consent"));
    }

    #[test]
    fn oauth_error_without_known_code_keeps_raw_error() {
        let body = serde_json::json!({"error": "weird", "error_description": "AADSTS999999: x"});
        let err = oauth_error(&body, 400);
        assert_eq!(err.code.as_deref(), Some("AADSTS999999"));
        assert!(err.summary.contains("weird"));
    }

    #[test]
    fn reads_username_from_token_claims() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"upn":"ada@contoso.com","oid":"1"}"#);
        let token = format!("h.{payload}.s");
        assert_eq!(
            username_from_token(&token).as_deref(),
            Some("ada@contoso.com")
        );
        assert_eq!(username_from_token("opaque-token"), None);
    }

    #[test]
    fn parses_status_message_count() {
        let lines = vec![
            "* CAPABILITY IMAP4rev1".to_owned(),
            "* STATUS \"INBOX\" (MESSAGES 1234)".to_owned(),
        ];
        assert_eq!(parse_messages(&lines), Some(1234));
        assert_eq!(parse_messages(&[]), None);
    }

    #[test]
    fn args_require_client_id_and_validate_tenant() {
        let none = |_: &str| None;
        let parse = |a: &[&str]| parse_args(a.iter().map(|s| s.to_string()), none);
        assert!(parse(&[]).is_err());
        assert!(
            parse(&["--client-id", "abc"]).is_err(),
            "tenant is required"
        );
        assert!(parse(&["--client-id", "abc", "--tenant", "a/../b"]).is_err());
        assert!(parse(&["--client-id", "abc", "--tenant", ".."]).is_err());
        assert!(parse(&["--client-id", "abc", "--tenant", "."]).is_err());
        assert!(parse(&["--bogus"]).is_err());
        let args = parse(&["--client-id", "abc", "--tenant", "contoso.onmicrosoft.com"])
            .unwrap()
            .unwrap();
        assert_eq!(args.tenant, "contoso.onmicrosoft.com");
        assert!(parse(&["--help"]).unwrap().is_none());
    }
}
