//! TCP/UDP streams over the API (Go's `streams.go`), applied live to the stream manager.

mod common;

use std::time::Duration;

use reqwest::{Client, Method};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const ADMIN: &str = r#"{"name":"Admin","email":"admin@test.com","password":"secret123"}"#;

async fn send(c: &Client, app: &common::TestApp, m: Method, path: &str, body: &str) -> (u16, Value) {
    let mut r = c.request(m, format!("{}{path}", app.base));
    if !body.is_empty() {
        r = r.header("content-type", "application/json").body(body.to_string());
    }
    let r = r.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

async fn login(app: &common::TestApp) -> Client {
    let c = Client::builder().cookie_store(true).build().unwrap();
    assert_eq!(send(&c, app, Method::POST, "/api/setup", ADMIN).await.0, 201);
    c
}

fn stream(protocol: &str, listen: i64, host: &str, forward: i64) -> String {
    json!({"protocol": protocol, "listen_port": listen, "forward_host": host, "forward_port": forward}).to_string()
}

// The proxy is off, so nothing binds; the ports stay clear of the fixture's 15432 and 15353.
#[tokio::test]
async fn stream_rules() {
    let app = common::start().await;
    let c = login(&app).await;
    for body in [stream("tcp", 25432, "db", 5432), stream("udp", 25353, "10.0.0.53", 53)] {
        assert_eq!(send(&c, &app, Method::POST, "/api/streams", &body).await.0, 201);
    }
    for (body, code) in [
        (stream("sctp", 9000, "a", 1), "stream_protocol_invalid"),
        (stream("tcp", 0, "a", 1), "stream_ports_invalid"),
        (stream("tcp", 9000, "a", 65536), "stream_ports_invalid"),
        (stream("tcp", 9000, "a/b", 1), "stream_forward_host_invalid"),
        (stream("tcp", 9000, " ", 1), "stream_forward_host_invalid"),
    ] {
        let (status, res) = send(&c, &app, Method::POST, "/api/streams", &body).await;
        assert_eq!((status, res["code"].as_str()), (400, Some(code)), "{body}: {res}");
    }
    let (status, res) = send(&c, &app, Method::POST, "/api/streams", &stream("tcp", 81, "a", 1)).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("stream_port_reserved")), "{res}");
    assert_eq!(res["params"], json!({"port": "81", "addr": ":81"}));
    let (status, res) = send(&c, &app, Method::POST, "/api/streams", &stream("udp", 81, "a", 1)).await;
    assert_eq!(status, 201, "udp may use the panel's port: {res}");
    let (status, res) = send(&c, &app, Method::POST, "/api/streams", &stream("TCP", 25432, "b", 1)).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("stream_port_taken")), "{res}");
    assert_eq!(res["params"], json!({"protocol": "tcp", "port": "25432"}));

    // An edit may keep its own port, but not take another stream's.
    let (status, res) = send(&c, &app, Method::PUT, "/api/streams/1", &stream("tcp", 25432, "db2", 5432)).await;
    assert_eq!(status, 200, "{res}");
    assert_eq!((res["stream"]["forward_host"].as_str(), &res["traefik_restarted"]), (Some("db2"), &json!(false)));
    let (status, res) = send(&c, &app, Method::PUT, "/api/streams/3", &stream("udp", 25353, "a", 1)).await;
    assert_eq!((status, res["code"].as_str()), (400, Some("stream_port_taken")), "{res}");
    let (status, res) = send(&c, &app, Method::PUT, "/api/streams/999", &stream("tcp", 9000, "a", 1)).await;
    assert_eq!((status, res["code"].as_str()), (404, Some("stream_not_found")));
    let (status, res) = send(&c, &app, Method::DELETE, "/api/streams/999", "").await;
    assert_eq!((status, res["code"].as_str()), (404, Some("stream_not_found")));
}

/// A TCP server that echoes what it reads.
async fn echo() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn streams_apply_live() {
    let app = common::start_configured(|c| c.proxy = true).await;
    let c = login(&app).await;
    let (up, port) = (echo().await, common::free_port());

    let (status, res) = send(&c, &app, Method::POST, "/api/streams", &stream("tcp", port.into(), "127.0.0.1", up.into())).await;
    assert_eq!(status, 201, "{res}");
    assert_eq!(res["traefik_restarted"], false);
    assert_eq!(res["stream"]["listen_port"], port);
    assert_eq!(res["stream"]["enabled"], true);

    let mut s = TcpStream::connect(("127.0.0.1", port)).await.expect("the stream listens at once");
    s.write_all(b"ping").await.unwrap();
    let mut buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf, b"ping");
    drop(s);

    let (status, list) = send(&c, &app, Method::GET, "/api/streams", "").await;
    assert_eq!(status, 200);
    assert_eq!(list[0]["published"], Value::Null);
    assert!(list[0].as_object().unwrap().contains_key("published"));

    let id = res["stream"]["id"].as_i64().unwrap();
    let (status, res) = send(&c, &app, Method::DELETE, &format!("/api/streams/{id}"), "").await;
    assert_eq!((status, res), (200, json!({"stream": null, "traefik_restarted": false})));
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err(), "the port stops accepting");
}
