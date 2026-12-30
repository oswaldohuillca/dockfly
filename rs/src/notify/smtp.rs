//! A small SMTP client: what Go's `net/smtp` does for the email channel (EHLO, STARTTLS, AUTH PLAIN,
//! MAIL, RCPT, DATA, QUIT), with its guards: no password in clear except to localhost, no CR or LF
//! in the envelope, dot-stuffed data.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustls_platform_verifier::ConfigVerifierExt;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A reply line longer than this, or a reply with more lines, is a broken server.
const MAX_LINE: u64 = 4096;
const MAX_LINES: usize = 1000;

/// A connection, plain or TLS.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub struct Client {
    conn: BufReader<Box<dyn Io>>,
    /// The host the user configured: the TLS name and what `AUTH` checks for localhost.
    server_name: String,
    tls: bool,
    /// The EHLO extensions; `None` until the first hello.
    ext: Option<Vec<String>>,
}

/// Go's `net.JoinHostPort`.
fn join_host_port(host: &str, port: i64) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

async fn tls(io: Box<dyn Io>, host: &str) -> std::io::Result<tokio_rustls::client::TlsStream<Box<dyn Io>>> {
    crate::install_crypto_provider();
    let config = ClientConfig::with_platform_verifier().map_err(std::io::Error::other)?;
    let name = ServerName::try_from(host.to_string()).map_err(|_| std::io::Error::other("invalid server name"))?;
    TlsConnector::from(Arc::new(config)).connect(name, io).await
}

impl Client {
    /// Connects to `host:port`, with TLS from the start when `implicit_tls`, and reads the greeting.
    pub async fn dial(host: &str, port: i64, implicit_tls: bool) -> Result<Client> {
        let addr = join_host_port(host, port);
        let connect = async {
            let tcp = TcpStream::connect(addr.as_str()).await?;
            let io: Box<dyn Io> = if implicit_tls { Box::new(tls(Box::new(tcp), host).await?) } else { Box::new(tcp) };
            Ok::<_, std::io::Error>(io)
        };
        let io = match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
            Ok(Ok(io)) => io,
            Ok(Err(e)) => bail!("connecting to {addr}: {e}"),
            Err(_) => bail!("connecting to {addr}: i/o timeout"),
        };
        Client::new(io, host, implicit_tls).await
    }

    /// Go's `smtp.NewClient`: reads the 220 greeting.
    pub async fn new(io: Box<dyn Io>, host: &str, tls: bool) -> Result<Client> {
        let mut c = Client { conn: BufReader::new(io), server_name: host.to_string(), tls, ext: None };
        let (code, msg) = read_reply(&mut c.conn).await?;
        check(220, code, &msg)?;
        Ok(c)
    }

    async fn cmd(&mut self, expect: u16, line: &str) -> Result<String> {
        self.conn.write_all(format!("{line}\r\n").as_bytes()).await?;
        self.conn.flush().await?;
        let (code, msg) = read_reply(&mut self.conn).await?;
        check(expect, code, &msg)?;
        Ok(msg)
    }

    async fn ehlo(&mut self) -> Result<()> {
        let msg = self.cmd(250, "EHLO localhost").await?;
        self.ext = Some(msg.lines().skip(1).map(|l| l.split(' ').next().unwrap_or("").to_string()).collect());
        Ok(())
    }

    /// EHLO, or HELO when the server does not know it; once per connection.
    async fn hello(&mut self) -> Result<()> {
        if self.ext.is_some() {
            return Ok(());
        }
        if self.ehlo().await.is_err() {
            self.cmd(250, "HELO localhost").await?;
            self.ext = Some(Vec::new());
        }
        Ok(())
    }

    fn has(&self, ext: &str) -> bool {
        self.ext.as_ref().is_some_and(|e| e.iter().any(|x| x == ext))
    }

    /// Upgrades the connection with `STARTTLS` and says hello again.
    pub async fn start_tls(mut self) -> Result<Client> {
        self.hello().await?;
        self.cmd(220, "STARTTLS").await?;
        // Anything already buffered was sent in clear before the handshake: an injection.
        if !self.conn.buffer().is_empty() {
            bail!("unexpected data before the TLS handshake");
        }
        let io: Box<dyn Io> = Box::new(tls(self.conn.into_inner(), &self.server_name).await?);
        let mut c = Client { conn: BufReader::new(io), server_name: self.server_name, tls: true, ext: None };
        c.ehlo().await?;
        Ok(c)
    }

    /// `AUTH PLAIN`, refused over a connection that is neither TLS nor to localhost, as Go's
    /// `smtp.PlainAuth`.
    pub async fn auth_plain(&mut self, username: &str, password: &str) -> Result<()> {
        self.hello().await?;
        if !self.tls && !matches!(self.server_name.as_str(), "localhost" | "127.0.0.1" | "::1") {
            bail!("unencrypted connection");
        }
        let resp = STANDARD.encode(format!("\0{username}\0{password}"));
        self.conn.write_all(format!("AUTH PLAIN {resp}\r\n").as_bytes()).await?;
        self.conn.flush().await?;
        match read_reply(&mut self.conn).await? {
            (235, _) => Ok(()),
            (334, _) => bail!("unexpected server challenge"),
            (code, msg) => bail!("{code:03} {msg}"),
        }
    }

    /// MAIL, RCPT for each recipient and DATA. Every address is checked before MAIL.
    pub async fn send_mail(&mut self, from: &str, to: &[String], data: &[u8]) -> Result<()> {
        for line in std::iter::once(from).chain(to.iter().map(String::as_str)) {
            validate_line(line)?;
        }
        self.hello().await?;
        let mut mail = format!("MAIL FROM:<{from}>");
        if self.has("8BITMIME") {
            mail += " BODY=8BITMIME";
        }
        if self.has("SMTPUTF8") {
            mail += " SMTPUTF8";
        }
        self.cmd(250, &mail).await?;
        for rcpt in to {
            self.cmd(25, &format!("RCPT TO:<{rcpt}>")).await.map_err(|e| anyhow!("recipient {rcpt}: {e:#}"))?;
        }
        self.cmd(354, "DATA").await?;
        self.conn.write_all(&dot_stuff(data)).await?;
        self.conn.flush().await?;
        let (code, msg) = read_reply(&mut self.conn).await?;
        check(250, code, &msg)
    }

    pub async fn quit(mut self) -> Result<()> {
        self.hello().await?;
        self.cmd(221, "QUIT").await.map(drop)
    }
}

/// Go's `smtp.validateLine`.
fn validate_line(line: &str) -> Result<()> {
    if line.contains(['\r', '\n']) {
        bail!("smtp: A line must not contain CR or LF");
    }
    Ok(())
}

/// Go's textproto check: a one-digit `expect` matches the class, two digits the first two, three
/// the code.
fn check(expect: u16, code: u16, msg: &str) -> Result<()> {
    let ok = match expect {
        1..10 => code / 100 == expect,
        10..100 => code / 10 == expect,
        _ => code == expect,
    };
    if ok { Ok(()) } else { Err(anyhow!("{code:03} {msg}")) }
}

/// One reply, multi-line ones (`250-…`) whole: the code and the lines' texts joined by `\n`.
async fn read_reply<R: AsyncBufRead + Unpin>(r: &mut R) -> Result<(u16, String)> {
    let mut lines = Vec::new();
    loop {
        let mut raw = Vec::new();
        if (&mut *r).take(MAX_LINE).read_until(b'\n', &mut raw).await? == 0 {
            bail!("unexpected EOF");
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\r', '\n']);
        let code = line.get(..3).filter(|c| c.bytes().all(|b| b.is_ascii_digit())).and_then(|c| c.parse::<u16>().ok());
        let Some(code) = code else { bail!("short response: {line}") };
        let more = match line.as_bytes().get(3) {
            None => false,
            Some(b' ') => false,
            Some(b'-') => true,
            Some(_) => bail!("invalid response: {line}"),
        };
        lines.push(line.get(4..).unwrap_or("").to_string());
        if !more {
            return Ok((code, lines.join("\n")));
        }
        if lines.len() >= MAX_LINES {
            bail!("reply too long");
        }
    }
}

/// The DATA payload as Go's `textproto.DotWriter` sends it: CRLF line ends, a `.` doubled at the
/// start of a line, and the final `.` line.
fn dot_stuff(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    if !data.is_empty() {
        for line in data.strip_suffix(b"\n").unwrap_or(data).split(|&b| b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.starts_with(b".") {
                out.push(b'.');
            }
            out.extend_from_slice(line);
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// Go's `mime.QEncoding.Encode("utf-8", s)`: `s` as is when it is printable ASCII, else encoded
/// words of at most 75 characters that never split a character.
pub fn q_encode(s: &str) -> String {
    const MAX_CONTENT: usize = 75 - "=?utf-8?q?".len() - "?=".len();
    if s.bytes().all(|b| (b' '..=b'~').contains(&b) || b == b'\t') {
        return s.to_string();
    }
    let mut out = String::from("=?utf-8?q?");
    let mut len = 0;
    for ch in s.chars() {
        let mut buf = [0u8; 4];
        let bytes = ch.encode_utf8(&mut buf).as_bytes();
        let plain = bytes.len() == 1 && (b' '..=b'~').contains(&bytes[0]) && !b"=?_".contains(&bytes[0]);
        let enc_len = if plain { 1 } else { 3 * bytes.len() };
        if len + enc_len > MAX_CONTENT {
            out += "?= =?utf-8?q?";
            len = 0;
        }
        for &b in bytes {
            match b {
                b' ' => out.push('_'),
                b'!'..=b'~' if !b"=?_".contains(&b) => out.push(b as char),
                _ => out += &format!("={b:02X}"),
            }
        }
        len += enc_len;
    }
    out + "?="
}

/// A one-connection SMTP server for the tests, advertising `AUTH PLAIN`.
#[cfg(test)]
pub(crate) mod fake {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    /// `replies` overrides the answer to the commands that start with a prefix (upper case). The
    /// handle yields every byte the client sent, once it quits or hangs up.
    pub async fn start(replies: &'static [(&'static str, &'static str)]) -> (u16, JoinHandle<String>) {
        let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = ln.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (conn, _) = ln.accept().await.unwrap();
            let (r, mut w) = conn.into_split();
            let mut r = BufReader::new(r);
            let mut seen = String::new();
            w.write_all(b"220 test ESMTP\r\n").await.unwrap();
            let mut in_data = false;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return seen;
                }
                seen += &line;
                if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        let _ = w.write_all(b"250 accepted\r\n").await;
                    }
                    continue;
                }
                let cmd = line.trim_end().to_ascii_uppercase();
                let reply = match replies.iter().find(|(p, _)| cmd.starts_with(*p)) {
                    Some((_, r)) => r.to_string(),
                    None if cmd.starts_with("EHLO") => "250-test\r\n250 AUTH PLAIN".to_string(),
                    None if cmd.starts_with("AUTH") => "235 ok".to_string(),
                    None if cmd == "DATA" => {
                        in_data = true;
                        "354 go ahead".to_string()
                    }
                    None if cmd == "QUIT" => "221 bye".to_string(),
                    None => "250 ok".to_string(),
                };
                let _ = w.write_all(format!("{reply}\r\n").as_bytes()).await;
                if cmd == "QUIT" {
                    return seen;
                }
            }
        });
        (port, task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn client(port: u16, host: &str) -> Client {
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        Client::new(Box::new(tcp), host, false).await.unwrap()
    }

    #[tokio::test]
    async fn smtp_dot_stuffing() {
        let (port, seen) = fake::start(&[]).await;
        let mut c = client(port, "127.0.0.1").await;
        c.send_mail("a@x.com", &["b@x.com".to_string()], b"Subject: x\r\n\r\n.hidden\r\nend\n").await.unwrap();
        c.quit().await.unwrap();
        let seen = seen.await.unwrap();
        let data = &seen[seen.find("DATA\r\n").unwrap() + 6..];
        assert!(data.starts_with("Subject: x\r\n\r\n..hidden\r\nend\r\n.\r\n"), "{data:?}");
        assert!(seen.contains("MAIL FROM:<a@x.com>\r\nRCPT TO:<b@x.com>\r\n"), "{seen:?}");
        assert_eq!(dot_stuff(b"a\r\nb"), b"a\r\nb\r\n.\r\n");
        assert_eq!(dot_stuff(b"..x\n"), b"...x\r\n.\r\n");
    }

    #[tokio::test]
    async fn smtp_lines_refuse_crlf() {
        for (from, to) in [("a@x.com\r\nRCPT TO:<evil@x.com>", "b@x.com"), ("a@x.com", "b@x.com\nDATA"), ("a@x.com", "b@x.com\r")] {
            let (port, seen) = fake::start(&[]).await;
            let mut c = client(port, "127.0.0.1").await;
            let err = c.send_mail(from, &["ok@x.com".to_string(), to.to_string()], b"x\r\n").await.unwrap_err();
            assert_eq!(err.to_string(), "smtp: A line must not contain CR or LF");
            drop(c);
            let seen = seen.await.unwrap();
            assert!(!seen.contains("MAIL") && !seen.contains("RCPT"), "{seen:?}");
        }
    }

    #[test]
    fn subject_is_q_encoded() {
        assert_eq!(q_encode("[Dockfly] Build ok"), "[Dockfly] Build ok");
        assert_eq!(q_encode("[Dockfly] Build #4 of “web” failed"), "=?utf-8?q?[Dockfly]_Build_#4_of_=E2=80=9Cweb=E2=80=9D_failed?=");
        let injected = q_encode("x\r\nBcc: evil@x.com");
        assert_eq!(injected, "=?utf-8?q?x=0D=0ABcc:_evil@x.com?=");
        assert!(!injected.contains(['\r', '\n']));
        let long = q_encode(&"é".repeat(40));
        let words: Vec<&str> = long.split(' ').collect();
        assert_eq!(words.len(), 4, "{long}");
        for w in words {
            assert!(w.len() <= 75 && w.starts_with("=?utf-8?q?") && w.ends_with("?="), "{w}");
            assert_eq!(w.matches("=C3=A9").count() * 6 + 12, w.len(), "no character is split: {w}");
        }
    }

    #[tokio::test]
    async fn multi_line_replies_are_read_whole() {
        let mut r = BufReader::new(&b"250-first\r\n250-second\r\n250 third\r\n354 next\r\n5"[..]);
        assert_eq!(read_reply(&mut r).await.unwrap(), (250, "first\nsecond\nthird".to_string()));
        assert_eq!(read_reply(&mut r).await.unwrap(), (354, "next".to_string()));
        assert_eq!(read_reply(&mut r).await.unwrap_err().to_string(), "short response: 5");
        assert_eq!(read_reply(&mut r).await.unwrap_err().to_string(), "unexpected EOF");
        assert!(check(25, 251, "").is_ok() && check(250, 251, "").is_err());
    }
}
