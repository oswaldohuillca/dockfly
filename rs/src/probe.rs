//! Whether a container is ready to take traffic (Go's `internal/probe`).

use std::sync::OnceLock;
use std::time::Duration;

const DIAL_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_TIMEOUT: Duration = Duration::from_secs(3);

fn client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            // reqwest's rustls needs it; without it the client would stay unbuilt for good.
            crate::install_crypto_provider();
            reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                // A redirect (to /login, for example) already proves the app responds.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()
        })
        .as_ref()
}

/// Whether `hostport` accepts connections or, with `path`, answers a GET below 400.
pub async fn ready(hostport: &str, path: &str) -> bool {
    if path.is_empty() {
        return matches!(tokio::time::timeout(DIAL_TIMEOUT, tokio::net::TcpStream::connect(hostport)).await, Ok(Ok(_)));
    }
    let Some(client) = client() else { return false };
    match client.get(format!("http://{hostport}{path}")).send().await {
        Ok(resp) => resp.status().as_u16() < 400,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Answers `/` with a redirect to `/login`, `/login` and anything else with a 500, and
    /// `/slow` never.
    async fn server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut conn, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match conn.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head);
                    let path = head.split(' ').nth(1).unwrap_or("");
                    let answer = match path {
                        "/" => "HTTP/1.1 302 Found\r\nLocation: /login\r\nContent-Length: 0\r\n\r\n",
                        "/slow" => return std::future::pending().await,
                        _ => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
                    };
                    let _ = conn.write_all(answer.as_bytes()).await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn probe_ready_cases() {
        crate::install_crypto_provider();
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().to_string();
        assert!(!ready(&closed, "").await, "a closed port");

        let addr = server().await;
        assert!(ready(&addr, "").await, "an open port");
        assert!(ready(&addr, "/").await, "a redirect answers, and it is not followed (/login answers 500)");
        assert!(!ready(&addr, "/boom").await, "a 500");

        let start = Instant::now();
        assert!(!ready(&addr, "/slow").await, "no answer");
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(2900) && waited < Duration::from_secs(6), "{waited:?}");
    }
}
