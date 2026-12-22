//! The channel kinds (Go's `senders.go`). The configurations hold secrets (webhook URLs, the bot
//! token, the SMTP password): none of them is `Debug`, and no error carries a URL.

use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use data_encoding::HEXLOWER;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use sha2::Sha256;

use super::smtp::{self, Client};
use super::{Event, Sender};

const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// What an error answer shows of its body.
const MAX_ERROR_BODY: usize = 512;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    crate::install_crypto_provider();
    reqwest::Client::builder().timeout(HTTP_TIMEOUT).user_agent("Dockfly").build().expect("the HTTP client's settings are fixed")
});

/// The secret fields of each kind: the API never returns them.
pub fn secret_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        "email" => &["password"],
        "discord" | "slack" => &["webhook_url"],
        "telegram" => &["bot_token"],
        "webhook" => &["secret", "url"],
        _ => &[],
    }
}

/// A channel's configuration, read from its JSON.
trait Config: DeserializeOwned + Sender + 'static {
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Parses a channel's configuration (JSON), with Go's error texts.
pub fn new_sender(kind: &str, config: &[u8]) -> Result<Box<dyn Sender>, String> {
    fn parse<T: Config>(config: &[u8]) -> Result<Box<dyn Sender>, String> {
        let s: T = serde_json::from_slice(config).map_err(|e| match e.classify() {
            // serde quotes the offending value, which may be a secret typed in the wrong field.
            serde_json::error::Category::Data => format!("invalid configuration: a field has the wrong type (line {}, column {})", e.line(), e.column()),
            _ => format!("invalid configuration: {e}"),
        })?;
        s.validate()?;
        Ok(Box::new(s))
    }
    match kind {
        "email" => parse::<Email>(config),
        "discord" => parse::<Discord>(config),
        "slack" => parse::<Slack>(config),
        "telegram" => parse::<Telegram>(config),
        "webhook" => parse::<Webhook>(config),
        _ => Err(format!("unknown channel kind: {kind:?}")),
    }
}

/// Go's `validURL`: an absolute http(s) URL with a host.
fn valid_url(raw: &str) -> Result<(), String> {
    let ok = raw.split_once("://").is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && url::Url::parse(raw).is_ok_and(|u| u.host_str().is_some_and(|h| !h.is_empty()));
    if ok { Ok(()) } else { Err("invalid URL".into()) }
}

/// A network error without the URL (Go's `hideURL`): Telegram's carries the bot token and a
/// Discord or Slack webhook URL is itself the secret. It ends in `last_error`, which every user sees.
fn network_error(e: reqwest::Error) -> anyhow::Error {
    let e = e.without_url();
    let mut text = format!("Post: {e}");
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text += &format!(": {s}");
        source = s.source();
    }
    anyhow!(text)
}

async fn post_json(raw_url: &str, body: Vec<u8>, headers: &[(&'static str, String)]) -> Result<()> {
    let url = reqwest::Url::parse(raw_url).map_err(|e| anyhow!("parse: {e}"))?;
    let mut req = HTTP.post(url).header(CONTENT_TYPE, "application/json").body(body);
    for (name, value) in headers {
        req = req.header(*name, value.as_str());
    }
    let mut resp = req.send().await.map_err(network_error)?;
    let status = resp.status().as_u16();
    if status >= 300 {
        let mut msg = Vec::new();
        while msg.len() < MAX_ERROR_BODY {
            match resp.chunk().await {
                Ok(Some(c)) => msg.extend_from_slice(&c),
                _ => break,
            }
        }
        msg.truncate(MAX_ERROR_BODY);
        bail!("responded {status}: {}", String::from_utf8_lossy(&msg).trim());
    }
    Ok(())
}

// --- Discord ---

#[derive(Deserialize, Default)]
#[serde(default)]
struct Discord {
    webhook_url: String,
}

impl Config for Discord {
    fn validate(&self) -> Result<(), String> {
        valid_url(&self.webhook_url)
    }
}

#[async_trait]
impl Sender for Discord {
    async fn send(&self, ev: &Event) -> Result<()> {
        let time = ev.time.unwrap_or_else(Utc::now).to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut embed = json!({
            "color": ev.severity.discord_color(), "description": ev.message, "footer": {"text": "Dockfly"},
            "timestamp": time, "title": ev.title,
        });
        if !ev.url.is_empty() {
            embed["url"] = json!(ev.url);
        }
        post_json(&self.webhook_url, json!({"embeds": [embed], "username": "Dockfly"}).to_string().into_bytes(), &[]).await
    }
}

// --- Slack ---

#[derive(Deserialize, Default)]
#[serde(default)]
struct Slack {
    webhook_url: String,
}

impl Config for Slack {
    fn validate(&self) -> Result<(), String> {
        valid_url(&self.webhook_url)
    }
}

/// What Slack reads as syntax: `<…>` are links and mentions.
fn slack_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[async_trait]
impl Sender for Slack {
    async fn send(&self, ev: &Event) -> Result<()> {
        let mut text = format!("{} *{}*\n{}", ev.severity.emoji(), slack_escape(&ev.title), slack_escape(&ev.message));
        if !ev.url.is_empty() {
            text += &format!("\n<{}|Open in Dockfly>", ev.url);
        }
        post_json(&self.webhook_url, json!({"text": text}).to_string().into_bytes(), &[]).await
    }
}

// --- Telegram ---

#[derive(Deserialize, Default)]
#[serde(default)]
struct Telegram {
    bot_token: String,
    chat_id: String,
    /// A self-hosted Bot API server (and the tests).
    api_url: String,
}

impl Config for Telegram {
    fn validate(&self) -> Result<(), String> {
        if self.bot_token.is_empty() || self.chat_id.is_empty() {
            return Err("required fields are missing: bot token and chat ID".into());
        }
        Ok(())
    }
}

/// Go's `html.EscapeString`.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('\'', "&#39;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&#34;")
}

#[async_trait]
impl Sender for Telegram {
    async fn send(&self, ev: &Event) -> Result<()> {
        let api = if self.api_url.is_empty() { "https://api.telegram.org" } else { self.api_url.as_str() };
        let mut text = format!("{} <b>{}</b>\n{}", ev.severity.emoji(), html_escape(&ev.title), html_escape(&ev.message));
        if !ev.url.is_empty() {
            text += &format!("\n<a href=\"{}\">Open in Dockfly</a>", html_escape(&ev.url));
        }
        let body = json!({"chat_id": self.chat_id, "disable_web_page_preview": true, "parse_mode": "HTML", "text": text});
        post_json(&format!("{api}/bot{}/sendMessage", self.bot_token), body.to_string().into_bytes(), &[]).await
    }
}

// --- Generic webhook ---

/// Sends the event as JSON. With a secret, signs the body with HMAC-SHA256 in `X-Dockfly-Signature`
/// (the way GitHub does), so the receiver can check it comes from Dockfly.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Webhook {
    url: String,
    secret: String,
}

impl Config for Webhook {
    fn validate(&self) -> Result<(), String> {
        valid_url(&self.url)
    }
}

#[async_trait]
impl Sender for Webhook {
    async fn send(&self, ev: &Event) -> Result<()> {
        let body = serde_json::to_vec(ev)?;
        let mut headers = vec![("X-Dockfly-Event", ev.kind.to_string())];
        if !self.secret.is_empty() {
            let mut mac = Hmac::<Sha256>::new_from_slice(self.secret.as_bytes()).expect("HMAC takes any key length");
            mac.update(&body);
            headers.push(("X-Dockfly-Signature", format!("sha256={}", HEXLOWER.encode(&mac.finalize().into_bytes()))));
        }
        post_json(&self.url, body, &headers).await
    }
}

// --- Email ---

#[derive(Deserialize, Default)]
#[serde(default)]
struct Email {
    host: String,
    port: i64,
    /// `starttls` (587), `tls` (465) or `none`.
    security: String,
    username: String,
    password: String,
    from: String,
    to: Vec<String>,
}

impl Config for Email {
    fn validate(&self) -> Result<(), String> {
        if self.host.is_empty() || self.port == 0 || self.from.is_empty() || self.to.is_empty() {
            return Err("required fields are missing: server, port, sender and recipients".into());
        }
        match self.security.as_str() {
            "starttls" | "tls" | "none" => Ok(()),
            _ => Err("invalid security: use starttls, tls or none".into()),
        }
    }
}

#[async_trait]
impl Sender for Email {
    async fn send(&self, ev: &Event) -> Result<()> {
        let c = Client::dial(&self.host, self.port, self.security == "tls").await?;
        self.deliver(c, ev).await
    }
}

impl Email {
    /// Everything after connecting; the tests hand it a connection.
    async fn deliver(&self, mut c: Client, ev: &Event) -> Result<()> {
        if self.security == "starttls" {
            c = c.start_tls().await.map_err(|e| anyhow!("STARTTLS: {e:#}"))?;
        }
        if !self.username.is_empty() {
            c.auth_plain(&self.username, &self.password).await.map_err(|e| anyhow!("authentication: {e:#}"))?;
        }
        c.send_mail(&self.from, &self.to, &self.message(ev)).await?;
        c.quit().await
    }

    fn message(&self, ev: &Event) -> Vec<u8> {
        let subject = smtp::q_encode(&format!("[Dockfly] {}", ev.title));
        // Go's RFC 1123 with a numeric zone.
        let date = ev.time.unwrap_or_else(Utc::now).format("%a, %d %b %Y %H:%M:%S %z");
        let mut body = ev.message.clone();
        if !ev.url.is_empty() {
            body += "\n\n";
            body += &ev.url;
        }
        // A lone CR or LF in the text would end a line (or the DATA) early: SMTP smuggling.
        let body = body.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
        format!(
            "From: {}\r\nTo: {}\r\nSubject: {subject}\r\nDate: {date}\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{}\r\n",
            self.from,
            self.to.join(", "),
            body,
        )
        .into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use chrono::DateTime;

    use super::super::{BUILD_FAILED, Severity};
    use super::*;

    fn ev() -> Event {
        Event {
            kind: BUILD_FAILED,
            severity: Severity::Error,
            title: "Build #4 of “web” failed".into(),
            message: "the build exited with code 1 <script>".into(),
            url: "https://dockfly.x/sites/1".into(),
            time: DateTime::<Utc>::from_timestamp(1_800_000_000, 0),
        }
    }

    fn email_to(port: u16, host: &str, security: &str) -> Email {
        Email {
            host: host.into(),
            port: port.into(),
            security: security.into(),
            username: "dock".into(),
            password: "pw".into(),
            from: "dockfly@x.com".into(),
            to: vec!["oswa@x.com".into(), "other@x.com".into()],
        }
    }

    #[test]
    fn email_body_has_only_crlf() {
        let mut e = ev();
        e.message = "x\r.\nMAIL FROM:<a@b>\r\ny\rz".into();
        let msg = email_to(25, "h", "none").message(&e);
        for (i, b) in msg.iter().enumerate() {
            if *b == b'\r' {
                assert_eq!(msg.get(i + 1), Some(&b'\n'), "lone CR at {i}");
            }
            if *b == b'\n' {
                assert!(i > 0 && msg[i - 1] == b'\r', "lone LF at {i}");
            }
        }
    }

    #[tokio::test]
    async fn email() {
        let (port, seen) = smtp::fake::start(&[]).await;
        // Without TLS, authentication is only allowed to localhost: just enough for the test.
        let config = json!({"host": "127.0.0.1", "port": port, "security": "none", "username": "dock", "password": "pw",
            "from": "dockfly@x.com", "to": ["oswa@x.com", "other@x.com"]});
        new_sender("email", config.to_string().as_bytes()).unwrap().send(&ev()).await.unwrap();
        let seen = seen.await.unwrap();

        let auth = seen.lines().find_map(|l| l.strip_prefix("AUTH PLAIN ")).expect("AUTH PLAIN");
        let auth = String::from_utf8(STANDARD.decode(auth.trim_end()).unwrap()).unwrap().replace('\0', "|");
        assert_eq!(format!("AUTH={auth}"), "AUTH=|dock|pw");

        let data = &seen[seen.find("DATA\r\n").unwrap() + 6..seen.find("\r\n.\r\n").unwrap() + 2];
        assert!(data.contains("Subject: =?utf-8?q?[Dockfly]_Build_#4_of_=E2=80=9Cweb=E2=80=9D_failed?=\r\n"), "{data}");
        assert!(data.contains("From: dockfly@x.com\r\nTo: oswa@x.com, other@x.com\r\n"), "{data}");
        assert!(data.contains("Date: Fri, 15 Jan 2027 08:00:00 +0000\r\n"), "{data}");
        assert!(data.ends_with("\r\n\r\nthe build exited with code 1 <script>\r\n\r\nhttps://dockfly.x/sites/1\r\n"), "{data}");
        assert!(!data.replace("\r\n", "").contains(['\r', '\n']), "every line ends in CRLF: {data:?}");
        assert!(seen.contains("RCPT TO:<oswa@x.com>\r\nRCPT TO:<other@x.com>\r\n") && seen.ends_with("QUIT\r\n"), "{seen}");

        let weird = json!({"host": "x", "port": 25, "security": "weird", "from": "a", "to": ["b"]});
        assert_eq!(new_sender("email", weird.to_string().as_bytes()).err().unwrap(), "invalid security: use starttls, tls or none");
    }

    #[tokio::test]
    async fn plain_auth_needs_tls() {
        // `mail.example` stands for any remote host; the connection reaches the fake server.
        let (port, seen) = smtp::fake::start(&[]).await;
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let c = Client::new(Box::new(tcp), "mail.example", false).await.unwrap();
        let err = email_to(port, "mail.example", "none").deliver(c, &ev()).await.unwrap_err();
        assert_eq!(format!("{err:#}"), "authentication: unencrypted connection");
        let seen = seen.await.unwrap();
        let creds = STANDARD.encode("\0dock\0pw");
        assert!(seen.starts_with("EHLO") && !seen.contains("AUTH") && !seen.contains("pw") && !seen.contains(&creds), "{seen:?}");
    }

    #[tokio::test]
    async fn smtp_reply_errors() {
        let (port, _seen) = smtp::fake::start(&[("AUTH", "535 5.7.8 bad")]).await;
        let err = email_to(port, "127.0.0.1", "none").send(&ev()).await.unwrap_err();
        assert_eq!(format!("{err:#}"), "authentication: 535 5.7.8 bad");

        let (port, _seen) = smtp::fake::start(&[("RCPT TO:<OTHER", "550 5.1.1 no such user")]).await;
        let err = email_to(port, "127.0.0.1", "none").send(&ev()).await.unwrap_err();
        assert_eq!(format!("{err:#}"), "recipient other@x.com: 550 5.1.1 no such user");

        // A multi-line answer is read whole: the next command gets its own answer.
        let (port, seen) = smtp::fake::start(&[("MAIL", "250-one\r\n250-two\r\n250 three")]).await;
        email_to(port, "127.0.0.1", "none").send(&ev()).await.unwrap();
        assert!(seen.await.unwrap().ends_with("QUIT\r\n"));
    }
}
