//! Where database backups are stored: on disk or in any S3-compatible bucket (Go's
//! `internal/objstore`). S3 requests are signed with AWS Signature V4, written by hand on `hmac` and
//! `sha2`: Go dropped the SDK on purpose and a signature test pins the algorithm byte for byte.

use std::fmt;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use futures_util::TryStreamExt;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Response};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::{ReaderStream, StreamReader};
use url::{Host, Url};

use crate::gitprovider::http::{SafeResolver, link_local_or_unspecified};

/// The object does not exist (look for it with `downcast_ref` on the error).
#[derive(Debug)]
pub struct NotFound;

impl fmt::Display for NotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the backup does not exist")
    }
}

impl std::error::Error for NotFound {}

#[async_trait]
pub trait Store: Send + Sync {
    /// Stores `size` bytes of `file` (read from its current position) under `key`.
    async fn put(&self, key: &str, file: tokio::fs::File, size: u64) -> anyhow::Result<()>;
    /// Fails with `NotFound` when there is no such object.
    async fn get(&self, key: &str) -> anyhow::Result<Box<dyn AsyncRead + Send + Unpin>>;
    /// Deleting what does not exist is not an error.
    async fn delete(&self, key: &str) -> anyhow::Result<()>;
    /// Checks that writing works.
    async fn check(&self) -> anyhow::Result<()>;
    /// Where the backups are stored.
    fn describe(&self) -> String;
}

/// Objects in a directory (mode 0700, files 0600).
pub struct Local {
    pub dir: PathBuf,
}

impl Local {
    /// The file of a key. A key is a relative path that never leaves the directory (Go refuses any
    /// `..`; an absolute key is refused here too instead of being cleaned into the directory).
    fn path(&self, key: &str) -> anyhow::Result<PathBuf> {
        if key.is_empty() || key.starts_with('/') || key.contains("..") || key.contains('\0') {
            bail!("invalid key");
        }
        Ok(self.dir.join(key))
    }

    async fn make_dir(path: &std::path::Path) -> io::Result<()> {
        tokio::fs::DirBuilder::new().recursive(true).mode(0o700).create(path).await
    }
}

/// Deletes the partial file unless the copy got to the end (the put can be dropped midway).
struct Partial(PathBuf, bool);

impl Drop for Partial {
    fn drop(&mut self) {
        if !self.1 {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[async_trait]
impl Store for Local {
    async fn put(&self, key: &str, mut file: tokio::fs::File, _size: u64) -> anyhow::Result<()> {
        let path = self.path(key)?;
        if let Some(parent) = path.parent() {
            Self::make_dir(parent).await?;
        }
        let mut tmp = path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        // No following a link planted at the temporary name.
        let mut out = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)
            .await?;
        let mut partial = Partial(tmp.clone(), false);
        tokio::io::copy(&mut file, &mut out).await?;
        tokio::io::AsyncWriteExt::flush(&mut out).await?;
        out.sync_all().await?;
        drop(out);
        tokio::fs::rename(&tmp, &path).await?;
        partial.1 = true;
        Ok(())
    }

    async fn get(&self, key: &str) -> anyhow::Result<Box<dyn AsyncRead + Send + Unpin>> {
        match tokio::fs::File::open(self.path(key)?).await {
            Ok(f) => Ok(Box::new(f)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(NotFound.into()),
            Err(e) => Err(e.into()),
        }
    }

    async fn delete(&self, key: &str) -> anyhow::Result<()> {
        match tokio::fs::remove_file(self.path(key)?).await {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    async fn check(&self) -> anyhow::Result<()> {
        Ok(Self::make_dir(&self.dir).await?)
    }

    fn describe(&self) -> String {
        self.dir.display().to_string()
    }
}

/// What an S3 error answer is read up to.
const MAX_ERROR_BODY: usize = 64 << 10;
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// Rejects link-local addresses (cloud metadata) through a malicious endpoint; loopback and private
/// ones stay allowed for a self-hosted MinIO. Redirects are not followed: a signed request must
/// not be sent anywhere else (Go follows them).
static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    crate::install_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(SafeResolver))
        .build()
        .expect("the HTTP client's settings are fixed")
});

/// Any S3-compatible storage. The secret key never appears in `Debug`, errors or logs.
pub struct S3 {
    /// "https://s3.eu-west-1.amazonaws.com", "https://<account>.r2.cloudflarestorage.com"...
    pub endpoint: String,
    /// "auto" on R2.
    pub region: String,
    pub bucket: String,
    /// Directory inside the bucket.
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
}

impl fmt::Debug for S3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3").field("bucket", &self.bucket).field("prefix", &self.prefix).finish_non_exhaustive()
    }
}

impl S3 {
    /// Path style (endpoint/bucket/key), which every S3-compatible service understands.
    pub fn object_url(&self, key: &str) -> String {
        let p = self.prefix.trim_matches('/');
        let key = if p.is_empty() { key.to_string() } else { format!("{p}/{key}") };
        let path = key.split('/').map(uri_encode).collect::<Vec<_>>().join("/");
        format!("{}/{}/{}", self.endpoint.trim_end_matches('/'), uri_encode(&self.bucket), path)
    }

    /// Signs and sends a request; `body` is its content and exact length (always sent as given).
    async fn send(&self, method: Method, key: &str, body: Option<(reqwest::Body, u64)>) -> anyhow::Result<Response> {
        let url = Url::parse(&self.object_url(key)).map_err(|_| anyhow!("invalid S3 endpoint"))?;
        check_destination(&url)?;
        let mut headers = HeaderMap::new();
        if body.is_some() {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/gzip"));
        }
        sign(method.as_str(), &url, &mut headers, UNSIGNED_PAYLOAD, Utc::now(), &self.access_key, &self.secret_key, &self.region)?;
        let mut req = CLIENT.request(method, url);
        if let Some((body, len)) = body {
            headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
            req = req.body(body);
        }
        req.headers(headers).send().await.map_err(|e| anyhow!(network_error(e)))
    }

    /// Sends and turns any status of 300 or more into the error of `s3_error`.
    async fn run(&self, method: Method, key: &str, body: Option<(reqwest::Body, u64)>) -> anyhow::Result<()> {
        let resp = self.send(method, key, body).await?;
        if resp.status().as_u16() >= 300 {
            return Err(s3_error(resp).await);
        }
        let _ = resp.bytes().await; // lets the connection be reused
        Ok(())
    }
}

#[async_trait]
impl Store for S3 {
    async fn put(&self, key: &str, file: tokio::fs::File, size: u64) -> anyhow::Result<()> {
        let body = reqwest::Body::wrap_stream(ReaderStream::new(file.take(size)));
        self.run(Method::PUT, key, Some((body, size))).await
    }

    async fn get(&self, key: &str) -> anyhow::Result<Box<dyn AsyncRead + Send + Unpin>> {
        let resp = self.send(Method::GET, key, None).await?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(NotFound.into());
        }
        if status >= 300 {
            return Err(s3_error(resp).await);
        }
        Ok(Box::new(StreamReader::new(Box::pin(resp.bytes_stream().map_err(io::Error::other)))))
    }

    async fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.run(Method::DELETE, key, None).await
    }

    /// Uploads and deletes a small object: that checks the credentials, the bucket and the write
    /// permission all at once.
    async fn check(&self) -> anyhow::Result<()> {
        let key = ".dockfly-check";
        self.run(Method::PUT, key, Some((reqwest::Body::from("ok"), 2))).await?;
        self.delete(key).await
    }

    fn describe(&self) -> String {
        let s = format!("{}/{}", self.bucket, self.prefix.trim_matches('/'));
        format!("s3://{}", s.strip_suffix('/').unwrap_or(&s))
    }
}

/// The resolver never sees hosts that are IP literals, so they are checked before sending.
fn check_destination(url: &Url) -> anyhow::Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        bail!("unsupported protocol scheme {:?}", url.scheme());
    }
    let ip: IpAddr = match url.host() {
        Some(Host::Ipv4(ip)) => ip.into(),
        Some(Host::Ipv6(ip)) => ip.into(),
        _ => return Ok(()),
    };
    if link_local_or_unspecified(ip) {
        bail!("destination not allowed (metadata/link-local): {}", ip.to_canonical());
    }
    Ok(())
}

/// The causes of a network error, without the URL.
fn network_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        text += &format!(": {s}");
        source = s.source();
    }
    text
}

/// The error of an S3 answer, from the `<Code>` and `<Message>` of its body.
async fn s3_error(mut resp: Response) -> anyhow::Error {
    let status = resp.status();
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY {
        match resp.chunk().await {
            Ok(Some(c)) => body.extend_from_slice(&c),
            _ => break,
        }
    }
    body.truncate(MAX_ERROR_BODY);
    let body = String::from_utf8_lossy(&body);
    let code = xml_text(&body, "Code");
    match code.as_str() {
        "NoSuchBucket" => anyhow!("the bucket does not exist"),
        "InvalidAccessKeyId" | "SignatureDoesNotMatch" => anyhow!("wrong credentials ({code})"),
        "AccessDenied" => anyhow!("access denied: the key has no write permission on the bucket"),
        "" => anyhow!("S3 responded {status}"),
        _ => anyhow!("S3: {code} {}", xml_text(&body, "Message")),
    }
}

/// The text of the first `<name>` element, entities decoded; empty if there is none. A text scan:
/// the error body is a flat `<Error>` and no XML crate is worth it.
fn xml_text(body: &str, name: &str) -> String {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let Some(start) = body.find(&open).map(|i| i + open.len()) else { return String::new() };
    let Some(len) = body[start..].find(&close) else { return String::new() };
    body[start..start + len].replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&apos;", "'").replace("&amp;", "&")
}

// --- AWS Signature V4 ---

/// Signs a request: sets `x-amz-content-sha256`, `x-amz-date`, `host` and `authorization` in
/// `headers`. The signed headers are `host`, `content-type`, `range` and `x-amz-*`. The body is not
/// signed when it is streamed (`UNSIGNED-PAYLOAD`).
#[allow(clippy::too_many_arguments)]
pub fn sign(
    method: &str,
    url: &Url,
    headers: &mut HeaderMap,
    payload_hash: &str,
    now: DateTime<Utc>,
    access_key: &str,
    secret_key: &str,
    region: &str,
) -> anyhow::Result<()> {
    let region = if region.is_empty() { "us-east-1" } else { region };
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let day = now.format("%Y%m%d").to_string();

    let value = |s: &str| HeaderValue::from_str(s).map_err(|_| anyhow!("invalid characters in the S3 settings"));
    let mut host = url.host_str().unwrap_or_default().to_string();
    if let Some(port) = url.port() {
        host += &format!(":{port}");
    }
    headers.insert(HeaderName::from_static("x-amz-content-sha256"), value(payload_hash)?);
    headers.insert(HeaderName::from_static("x-amz-date"), value(&amz_date)?);
    headers.insert(HeaderName::from_static("host"), value(&host)?);

    let mut names: Vec<&str> = headers
        .keys()
        .map(|k| k.as_str())
        .filter(|k| matches!(*k, "host" | "content-type" | "range") || k.starts_with("x-amz-"))
        .collect();
    names.sort_unstable();
    let mut canon_headers = String::new();
    for k in &names {
        let v = headers.get(*k).and_then(|v| v.to_str().ok()).unwrap_or("").trim();
        canon_headers += &format!("{k}:{v}\n");
    }
    let signed = names.join(";");

    let mut query: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (uri_encode(&k), uri_encode(&v))).collect();
    query.sort();
    let query = query.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");

    let canonical = [method, url.path(), query.as_str(), canon_headers.as_str(), signed.as_str(), payload_hash].join("\n");
    let scope = format!("{day}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", HEXLOWER.encode(&Sha256::digest(canonical.as_bytes())));

    let key = hmac(format!("AWS4{secret_key}").as_bytes(), &day);
    let key = hmac(&key, region);
    let key = hmac(&key, "s3");
    let key = hmac(&key, "aws4_request");
    let sig = HEXLOWER.encode(&hmac(&key, &to_sign));

    let auth = format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={sig}");
    headers.insert(HeaderName::from_static("authorization"), value(&auth)?);
    Ok(())
}

/// Encodes the way SigV4 requires: everything but A-Z a-z 0-9 - _ . ~
pub fn uri_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes any key length");
    m.update(data.as_bytes());
    m.finalize().into_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use reqwest::dns::Resolve;
    use tokio::io::AsyncReadExt;

    use super::*;

    fn s3_with(endpoint: &str) -> S3 {
        S3 { endpoint: endpoint.into(), region: String::new(), bucket: "b".into(), prefix: String::new(), access_key: "AK".into(), secret_key: "SK-very-secret".into() }
    }

    #[test]
    fn sigv4_aws_example() {
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("range", HeaderValue::from_static("bytes=0-9"));
        let now = DateTime::parse_from_rfc3339("2013-05-24T00:00:00Z").unwrap().to_utc();
        sign(
            "GET",
            &url,
            &mut headers,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            now,
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
        )
        .unwrap();
        let want = "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
            SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
            Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41";
        assert_eq!(headers["authorization"], want);
    }

    #[test]
    fn object_url() {
        let s = S3 { prefix: "/dockfly/".into(), bucket: "backups".into(), ..s3_with("https://s3.example.com/") };
        assert_eq!(s.object_url("postgres/2026 10 20.sql.gz"), "https://s3.example.com/backups/dockfly/postgres/2026%2010%2020.sql.gz");
        assert_eq!(s.describe(), "s3://backups/dockfly");
        assert_eq!(s3_with("https://x").describe(), "s3://b");
    }

    #[test]
    fn debug_hides_the_keys() {
        let text = format!("{:?}", s3_with("https://s3.example.com"));
        assert!(!text.contains("SK-very-secret") && !text.contains("AK"), "{text}");
    }

    #[tokio::test]
    async fn resolver_refuses_link_local_names() {
        // An IP literal resolves to itself without DNS: a name that only answers fe80::1.
        let err = SafeResolver.resolve("fe80::1".parse().unwrap()).await.err().expect("link-local is refused");
        assert!(err.to_string().contains("not allowed"), "{err}");
        assert_eq!(SafeResolver.resolve("127.0.0.1".parse().unwrap()).await.ok().unwrap().count(), 1);
    }

    #[tokio::test]
    async fn link_local_endpoints_fail_before_any_request() {
        for endpoint in ["http://169.254.169.254", "http://[fe80::1]:9", "http://0.0.0.0:9"] {
            let err = s3_with(endpoint).delete("x").await.unwrap_err().to_string();
            assert!(err.contains("destination not allowed"), "{endpoint}: {err}");
        }
    }

    async fn file_with(dir: &std::path::Path, content: &[u8]) -> tokio::fs::File {
        let p = dir.join("src");
        std::fs::write(&p, content).unwrap();
        tokio::fs::File::open(p).await.unwrap()
    }

    #[tokio::test]
    async fn local() {
        let dir = tempfile::tempdir().unwrap();
        let l = Local { dir: dir.path().join("objects") };
        l.put("pg/1.sql.gz", file_with(dir.path(), b"data").await, 4).await.unwrap();
        let mut got = String::new();
        l.get("pg/1.sql.gz").await.unwrap().read_to_string(&mut got).await.unwrap();
        assert_eq!(got, "data");
        l.delete("pg/1.sql.gz").await.unwrap();
        l.delete("pg/1.sql.gz").await.unwrap(); // already gone
        let err = l.get("pg/1.sql.gz").await.err().expect("the object is gone");
        assert!(err.downcast_ref::<NotFound>().is_some(), "{err}");
        assert_eq!(l.describe(), dir.path().join("objects").display().to_string());
    }

    #[tokio::test]
    async fn local_store_contains_keys() {
        let dir = tempfile::tempdir().unwrap();
        let l = Local { dir: dir.path().join("objects") };
        for key in ["../x", "/abs", "a/../../x", "", "a/..", "x\0y"] {
            assert!(l.put(key, file_with(dir.path(), b"x").await, 1).await.is_err(), "put {key:?}");
            assert!(l.get(key).await.is_err(), "get {key:?}");
            assert!(l.delete(key).await.is_err(), "delete {key:?}");
        }
        assert!(!dir.path().join("x").exists() && !dir.path().join("abs").exists());
        // What is stored is private: folders 0700, files 0600, no leftover temp file.
        l.put("app/b.sql.gz", file_with(dir.path(), b"x").await, 1).await.unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&l.dir), 0o700);
        assert_eq!(mode(&l.dir.join("app")), 0o700);
        assert_eq!(mode(&l.dir.join("app/b.sql.gz")), 0o600);
        let names: Vec<_> = std::fs::read_dir(l.dir.join("app")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["b.sql.gz"]);
    }

    #[tokio::test]
    async fn put_does_not_follow_a_link_and_leaves_no_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let l = Local { dir: dir.path().join("objects") };
        std::fs::create_dir_all(l.dir.join("app")).unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, l.dir.join("app/b.sql.gz.tmp")).unwrap();
        assert!(l.put("app/b.sql.gz", file_with(dir.path(), b"x").await, 1).await.is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(!l.dir.join("app/b.sql.gz").exists());
    }
}
