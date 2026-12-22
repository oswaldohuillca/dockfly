//! S3 against local servers: nothing here contacts a real S3.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use dockfly::objstore::{NotFound, S3, Store, sign};
use reqwest::header::HeaderValue;
use tokio::io::AsyncReadExt;
use url::Url;

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn s3(endpoint: &str) -> S3 {
    S3 { endpoint: endpoint.into(), region: "us-east-1".into(), bucket: "b".into(), prefix: String::new(), access_key: "AK".into(), secret_key: "SK".into() }
}

fn reply(status: u16, body: &'static str) -> Response {
    Response::builder().status(status).body(Body::from(body)).unwrap()
}

async fn file_with(dir: &std::path::Path, content: &[u8]) -> tokio::fs::File {
    let p = dir.join("src");
    std::fs::write(&p, content).unwrap();
    tokio::fs::File::open(p).await.unwrap()
}

#[tokio::test]
async fn s3_errors_match_go() {
    let unsigned = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = unsigned.clone();
    let app = Router::new().fallback(move |req: Request| {
        let seen = seen.clone();
        async move {
            let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            if !auth.starts_with("AWS4-HMAC-SHA256 Credential=AK/") {
                seen.lock().unwrap().push(format!("{} {}", req.method(), req.uri()));
            }
            let path = req.uri().path().to_string();
            match (req.method().as_str(), path.as_str()) {
                ("PUT", "/b/nb") => reply(404, "<Error><Code>NoSuchBucket</Code></Error>"),
                ("PUT", "/b/sig") => reply(403, "<Error><Code>SignatureDoesNotMatch</Code></Error>"),
                ("PUT", "/b/key") => reply(403, "<Error><Code>InvalidAccessKeyId</Code></Error>"),
                ("PUT", "/b/weird") => reply(400, "<Error><Code>Weird</Code><Message>a &amp; b</Message></Error>"),
                ("PUT", "/b/html") => reply(500, "<html>oops</html>"),
                ("PUT", _) => reply(403, "<Error><Code>AccessDenied</Code><Message>no</Message></Error>"),
                ("GET", _) => reply(404, ""),
                _ => reply(204, ""),
            }
        }
    });
    let s = s3(&serve(app).await);
    let dir = tempfile::tempdir().unwrap();

    let err = s.check().await.unwrap_err().to_string();
    assert!(err.contains("write permission"), "{err}");
    let err = s.get("x").await.err().expect("a missing object");
    assert!(err.downcast_ref::<NotFound>().is_some(), "{err}");

    for (key, want) in [
        ("nb", "the bucket does not exist"),
        ("sig", "wrong credentials (SignatureDoesNotMatch)"),
        ("key", "wrong credentials (InvalidAccessKeyId)"),
        ("weird", "S3: Weird a & b"),
        ("html", "S3 responded 500 Internal Server Error"),
    ] {
        let err = s.put(key, file_with(dir.path(), b"x").await, 1).await.unwrap_err().to_string();
        assert_eq!(err, want, "{key}");
        assert!(!err.contains("SK"), "{err}");
    }
    assert!(unsigned.lock().unwrap().is_empty(), "unsigned requests: {:?}", unsigned.lock().unwrap());
}

#[tokio::test]
async fn s3_put_streams_with_length() {
    type Seen = (String, HeaderMap, Bytes);
    let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
    let sink = seen.clone();
    let app = Router::new().fallback(move |req: Request| {
        let sink = sink.clone();
        async move {
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            sink.lock().unwrap().push((format!("{} {}", parts.method, parts.uri), parts.headers, bytes));
            reply(200, "")
        }
    });
    let base = serve(app).await;
    let mut s = s3(&base);
    s.prefix = "dockfly".into();
    let dir = tempfile::tempdir().unwrap();
    s.put("pg/1 a.sql.gz", file_with(dir.path(), b"hello gzip").await, 10).await.unwrap();

    let seen = seen.lock().unwrap();
    let (line, headers, body) = &seen[0];
    assert_eq!(line, "PUT /b/dockfly/pg/1%20a.sql.gz");
    assert_eq!(&body[..], b"hello gzip");
    assert_eq!(headers[header::CONTENT_LENGTH], "10");
    assert_eq!(headers[header::CONTENT_TYPE], "application/gzip");
    assert_eq!(headers["x-amz-content-sha256"], "UNSIGNED-PAYLOAD");
    let host = base.strip_prefix("http://").unwrap();
    assert_eq!(headers[header::HOST], host, "the Host that was signed carries the port");

    // Signing the same request again with what the server saw gives the same signature.
    let date = headers["x-amz-date"].to_str().unwrap();
    let now = chrono::NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%SZ").unwrap().and_utc();
    let mut again = reqwest::header::HeaderMap::new();
    again.insert(reqwest::header::CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
    let url = Url::parse(&format!("{base}/b/dockfly/pg/1%20a.sql.gz")).unwrap();
    sign("PUT", &url, &mut again, "UNSIGNED-PAYLOAD", now, "AK", "SK", "us-east-1").unwrap();
    assert_eq!(again["authorization"].as_bytes(), headers[header::AUTHORIZATION].as_bytes());
}

#[tokio::test]
async fn s3_get_streams_the_body() {
    let app = Router::new().fallback(|| async { (StatusCode::OK, "the object") });
    let s = s3(&serve(app).await);
    let mut got = String::new();
    s.get("k").await.unwrap().read_to_string(&mut got).await.unwrap();
    assert_eq!(got, "the object");
}

#[tokio::test]
async fn s3_refuses_link_local() {
    // The name-resolution half is a unit test in objstore.rs (it needs the crate-private resolver).
    for endpoint in ["http://169.254.169.254", "http://[fe80::1]"] {
        let err = s3(endpoint).check().await.unwrap_err().to_string();
        assert!(err.contains("destination not allowed"), "{endpoint}: {err}");
    }
    let app = Router::new().fallback(|| async { reply(200, "") });
    s3(&serve(app).await).check().await.unwrap(); // loopback works
}

#[tokio::test]
async fn s3_does_not_follow_redirects() {
    let hits = Arc::new(Mutex::new(0u32));
    let counter = hits.clone();
    let other = serve(Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            *counter.lock().unwrap() += 1;
            reply(200, "")
        }
    }))
    .await;
    let location = format!("{other}/stolen");
    let app = Router::new().fallback(move || {
        let location = location.clone();
        async move { Response::builder().status(307).header(header::LOCATION, location).body(Body::empty()).unwrap() }
    });
    let s = s3(&serve(app).await);
    let dir = tempfile::tempdir().unwrap();
    assert!(s.put("k", file_with(dir.path(), b"x").await, 1).await.is_err());
    assert!(s.get("k").await.is_err());
    assert!(s.delete("k").await.is_err());
    assert_eq!(*hits.lock().unwrap(), 0, "the other server must get nothing");
}
