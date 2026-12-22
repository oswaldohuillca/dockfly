//! The tunnel against a local axum panel: Go's `TestTunnel` plus the wire bytes and the edge cases.
//! The timing tests of the agent (backoff, silence) are unit tests in `src/tunnel/agent.rs`.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, BodyDataStream, Bytes, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use dockfly::tunnel::{Agent, Conn, DialError, Hub, Info, KEEPALIVE, Opener, Targets};
use futures_util::{FutureExt, StreamExt};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

fn info(version: &str) -> Info {
    Info {
        version: version.into(),
        hostname: "host".into(),
        addr: "127.0.0.1".into(),
        network: "dockfly".into(),
        since: chrono::Utc::now(),
    }
}

fn authorized(h: &HeaderMap) -> bool {
    h.get(header::AUTHORIZATION).is_some_and(|v| v.as_bytes() == b"Bearer ok")
}

async fn control(State(hub): State<Arc<Hub>>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, r#"{"error":"invalid token"}"#).into_response();
    }
    let version = headers.get("x-dockfly-agent-version").and_then(|v| v.to_str().ok()).unwrap_or("");
    hub.serve_control(7, info(version))
}

async fn data(State(hub): State<Arc<Hub>>, Path(id): Path<String>, req: Request) -> Response {
    if !authorized(req.headers()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    hub.serve_data(7, &id, req)
}

/// A panel with the same minimal authentication as the API: `Bearer ok` is server 7.
async fn panel(hub: Arc<Hub>) -> SocketAddr {
    let app = Router::new().route("/api/agent/control", get(control)).route("/api/agent/data/{id}", post(data)).with_state(hub);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn opener<F, Fut>(f: F) -> Opener
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<Conn>> + Send + 'static,
{
    Arc::new(move || f().boxed())
}

/// Serves an HTTP echo of the path over an in-memory connection, like the agent does with its API.
fn local_http() -> Opener {
    opener(|| async {
        let (a, b) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let svc = service_fn(|req: hyper::Request<hyper::body::Incoming>| async move {
                let text = format!("hello from the agent: {}", req.uri().path());
                Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(Bytes::from(text))))
            });
            let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(b), svc).await;
        });
        Ok(Box::new(a) as Conn)
    })
}

/// A TCP target that answers the upper-cased input once it sees the half-close.
async fn echo_target() -> Opener {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut data = Vec::new();
                let _ = c.read_to_end(&mut data).await;
                let _ = c.write_all(&data.to_ascii_uppercase()).await;
                let _ = c.shutdown().await;
            });
        }
    });
    opener(move || async move { Ok(Box::new(TcpStream::connect(addr).await?) as Conn) })
}

fn agent(addr: SocketAddr, token: &str, targets: Targets) -> Agent {
    Agent {
        panel_url: format!("http://{addr}"),
        token: token.into(),
        version: "1.2.3".into(),
        network: "dockfly".into(),
        targets,
    }
}

async fn next_line(body: &mut BodyDataStream) -> String {
    let chunk = timeout(Duration::from_secs(30), body.next()).await.expect("no line in time").expect("the stream ended").unwrap();
    String::from_utf8(chunk.to_vec()).unwrap()
}

/// A dial in the background, and the id of the connection it asks the agent to open.
async fn pending_dial(hub: &Arc<Hub>, body: &mut BodyDataStream) -> (JoinHandle<Result<Conn, DialError>>, String) {
    let h = hub.clone();
    let dial = tokio::spawn(async move { h.dial(7, "docker").await });
    let line = next_line(body).await;
    let v: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    (dial, v["open"].as_str().unwrap().to_string())
}

fn data_req(upgrade: bool) -> Request {
    let mut b = axum::http::Request::builder().method(Method::POST).uri("/");
    if upgrade {
        b = b.header(header::UPGRADE, "dockfly-tunnel");
    }
    b.body(Body::empty()).unwrap()
}

async fn status_and_text(resp: Response) -> (StatusCode, String) {
    let status = resp.status();
    let body = to_bytes(resp.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn read_until(s: &mut TcpStream, needle: &str) -> String {
    let mut got = Vec::new();
    let mut buf = [0u8; 1024];
    timeout(Duration::from_secs(5), async {
        while !String::from_utf8_lossy(&got).contains(needle) {
            let n = s.read(&mut buf).await.unwrap();
            assert!(n > 0, "the connection closed before {needle:?}");
            got.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}"));
    String::from_utf8_lossy(&got).into_owned()
}

#[tokio::test]
async fn tunnel_end_to_end() {
    let hub = Arc::new(Hub::default());
    let (tx, mut connected) = tokio::sync::mpsc::unbounded_channel::<i64>();
    hub.set_on_connect(Arc::new(move |id| {
        let _ = tx.send(id);
    }));
    let addr = panel(hub.clone()).await;

    assert!(matches!(hub.dial(7, "agent").await, Err(DialError::Offline)), "without an agent");

    let mut targets = Targets::new();
    targets.insert("agent".into(), local_http());
    targets.insert("docker".into(), echo_target().await);
    let stop = CancellationToken::new();
    let a = Arc::new(agent(addr, "ok", targets));
    let run = {
        let (a, stop) = (a.clone(), stop.clone());
        tokio::spawn(async move { a.run(stop).await })
    };
    let id = timeout(Duration::from_secs(5), connected.recv()).await.expect("the agent did not connect").unwrap();
    assert_eq!(id, 7);
    assert_eq!(hub.online(7).unwrap().version, "1.2.3");

    // Five concurrent HTTP requests, each over its own tunnel connection.
    let calls = (0..5).map(|i| {
        let hub = hub.clone();
        async move { hub.agent_call(7, Method::GET, &format!("/info/{i}"), None).await }
    });
    for (i, r) in futures_util::future::join_all(calls).await.into_iter().enumerate() {
        let (status, body) = r.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(String::from_utf8(body).unwrap(), format!("hello from the agent: /info/{i}"));
    }

    // Raw connection with half-close.
    let Ok(mut c) = hub.dial(7, "docker").await else { panic!("dial docker") };
    c.write_all(b"dump data").await.unwrap();
    c.shutdown().await.unwrap();
    let mut got = Vec::new();
    c.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"DUMP DATA");

    // A bad token does not connect, and its text is not echoed back.
    let bad = agent(addr, "s3cr3t-token", Targets::new());
    let err = bad.control(&CancellationToken::new()).await.unwrap_err().to_string();
    assert!(err.contains("401"), "{err}");
    assert!(!err.contains("s3cr3t-token"));

    stop.cancel();
    let _ = timeout(Duration::from_secs(5), run).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while hub.online(7).is_some() {
        assert!(Instant::now() < deadline, "the agent still shows as connected");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The requests as Go's `req.Write` emits them: Host, User-Agent, Content-Length, then the headers sorted.
#[tokio::test]
async fn go_agent_bytes() {
    let hub = Arc::new(Hub::default());
    let addr = panel(hub.clone()).await;

    let mut ctl = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /api/agent/control HTTP/1.1\r\nHost: {addr}\r\nUser-Agent: Go-http-client/1.1\r\nAuthorization: Bearer ok\r\n\
         X-Dockfly-Agent-Network: dockfly\r\nX-Dockfly-Agent-Version: 1.2.3\r\nAccept-Encoding: gzip\r\n\r\n"
    );
    ctl.write_all(req.as_bytes()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while hub.online(7).is_none() {
        assert!(Instant::now() < deadline, "the control request was not accepted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(hub.online(7).unwrap().version, "1.2.3");

    let dial = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.dial(7, "docker").await })
    };
    let got = read_until(&mut ctl, "\"target\":\"docker\"").await;
    let lower = got.to_ascii_lowercase();
    assert!(lower.starts_with("http/1.1 200"), "{got}");
    assert!(lower.contains("content-type: application/x-ndjson"));
    assert!(lower.contains("cache-control: no-store"));
    assert!(lower.contains("x-accel-buffering: no"));
    let at = got.find("{\"open\":\"").expect("an open line") + "{\"open\":\"".len();
    let id = &got[at..at + 32];

    let mut data = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST /api/agent/data/{id} HTTP/1.1\r\nHost: {addr}\r\nUser-Agent: Go-http-client/1.1\r\nContent-Length: 0\r\n\
         Authorization: Bearer ok\r\nConnection: Upgrade\r\nUpgrade: dockfly-tunnel\r\n\r\n"
    );
    data.write_all(req.as_bytes()).await.unwrap();
    let head = read_until(&mut data, "\r\n\r\n").await.to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 101"), "{head}");
    assert!(head.contains("upgrade: dockfly-tunnel"), "{head}");
    assert!(head.contains("connection: upgrade"), "{head}");

    // Raw bytes flow after the 101.
    let Ok(mut conn) = dial.await.unwrap() else { panic!("the dial failed") };
    conn.write_all(b"hello").await.unwrap();
    let mut five = [0u8; 5];
    timeout(Duration::from_secs(5), data.read_exact(&mut five)).await.unwrap().unwrap();
    assert_eq!(&five, b"hello");
}

#[tokio::test(start_paused = true)]
async fn ping_every_keepalive() {
    let hub = Hub::default();
    let mut body = hub.serve_control(7, info("1")).into_body().into_data_stream();
    let start = Instant::now();
    assert_eq!(next_line(&mut body).await, "{\"ping\":true}\n");
    assert!(start.elapsed() >= KEEPALIVE);
    assert!(start.elapsed() < KEEPALIVE + Duration::from_secs(1));
}

#[tokio::test]
async fn open_message_omits_empty_fields() {
    let hub = Arc::new(Hub::default());
    let mut body = hub.serve_control(7, info("1")).into_body().into_data_stream();
    let (_dial, id) = pending_dial(&hub, &mut body).await;
    assert_eq!(id.len(), 32);
    assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    // The line itself, as Go encodes it: no `ping`.
    let h = hub.clone();
    let _second = tokio::spawn(async move { h.dial(7, "agent").await });
    let line = next_line(&mut body).await;
    assert!(line.starts_with("{\"open\":\"") && line.ends_with("\",\"target\":\"agent\"}\n"), "{line}");
    assert!(!line.contains("ping"));
}

#[tokio::test]
async fn data_for_another_server_is_404() {
    let hub = Arc::new(Hub::default());
    let mut body = hub.serve_control(7, info("1")).into_body().into_data_stream();
    let (_dial, id) = pending_dial(&hub, &mut body).await;

    let (status, text) = status_and_text(hub.serve_data(8, &id, data_req(true))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, "unknown or expired connection\n");
    // The wrong server did not use it up: the right one still gets it.
    assert_eq!(hub.serve_data(7, &id, data_req(true)).status(), StatusCode::SWITCHING_PROTOCOLS);
}

#[tokio::test]
async fn unknown_connection_is_404() {
    let hub = Hub::default();
    let (status, text) = status_and_text(hub.serve_data(7, "00112233445566778899aabbccddeeff", data_req(true))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, "unknown or expired connection\n");
}

#[tokio::test]
async fn missing_upgrade_is_400() {
    let hub = Arc::new(Hub::default());
    let mut body = hub.serve_control(7, info("1")).into_body().into_data_stream();
    let (_dial, id) = pending_dial(&hub, &mut body).await;
    let (status, text) = status_and_text(hub.serve_data(7, &id, data_req(false))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(text, "expected Upgrade: dockfly-tunnel\n");
}

#[tokio::test]
async fn replaced_agent_ends_old_session() {
    let hub = Hub::default();
    let mut first = hub.serve_control(7, info("v1")).into_body().into_data_stream();
    assert_eq!(hub.online(7).unwrap().version, "v1");
    let _second = hub.serve_control(7, info("v2"));
    assert!(timeout(Duration::from_secs(5), first.next()).await.expect("the old session did not end").is_none());
    assert_eq!(hub.online(7).unwrap().version, "v2", "the old session's cleanup must not remove the new one");
}

#[tokio::test]
async fn disconnect_ends_the_session() {
    let hub = Hub::default();
    let mut body = hub.serve_control(7, info("v1")).into_body().into_data_stream();
    hub.disconnect(7);
    assert!(hub.online(7).is_none());
    assert!(timeout(Duration::from_secs(5), body.next()).await.expect("the session did not end").is_none());
    assert!(matches!(hub.dial(7, "agent").await, Err(DialError::Offline)));
}

#[tokio::test(start_paused = true)]
async fn dial_times_out() {
    let hub = Arc::new(Hub::default());
    let mut body = hub.serve_control(7, info("1")).into_body().into_data_stream();
    let start = Instant::now();
    let (dial, id) = pending_dial(&hub, &mut body).await;
    let Err(err) = dial.await.unwrap() else { panic!("the dial must time out") };
    assert_eq!(err, DialError::Timeout);
    assert_eq!(err.to_string(), "the agent did not respond in time");
    assert!(start.elapsed() >= Duration::from_secs(15));
    // The waiting entry is gone: a late data connection finds nothing.
    assert_eq!(hub.serve_data(7, &id, data_req(true)).status(), StatusCode::NOT_FOUND);
}

/// The dial was dropped before the agent came back: the entry is gone, so the late connection is refused.
/// (The closing of a connection that arrives after the requester left is a unit test in `hub.rs`.)
#[tokio::test]
async fn requester_gave_up_closes_the_conn() {
    let hub = Arc::new(Hub::default());
    let mut body = hub.serve_control(7, info("1")).into_body().into_data_stream();
    let (dial, id) = pending_dial(&hub, &mut body).await;
    dial.abort();
    let _ = dial.await;
    assert_eq!(hub.serve_data(7, &id, data_req(true)).status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn panel_error_text() {
    async fn answer(headers: HeaderMap) -> Response {
        match headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
            Some("Bearer 403") => (StatusCode::FORBIDDEN, r#"{"error":"x"}"#).into_response(),
            _ => StatusCode::BAD_GATEWAY.into_response(),
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/api/agent/control", get(answer));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let stop = CancellationToken::new();
    let err = agent(addr, "403", Targets::new()).control(&stop).await.unwrap_err();
    assert_eq!(err.to_string(), "the panel responded 403: x");
    let err = agent(addr, "other", Targets::new()).control(&stop).await.unwrap_err();
    assert_eq!(err.to_string(), "the panel responded 502 Bad Gateway");
}
