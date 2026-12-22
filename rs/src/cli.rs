//! The subcommands used from outside the server (a laptop, continuous integration) against the
//! Dockfly API: Go's `internal/cli`.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::mpsc;

const USAGE: &str = "usage: dockfly deploy <directory> --site <name> [--url URL] [--token TOKEN]

Publishes a directory (dist/, for example) as a new deployment of the site.

  --site   name (or id) of the site
  --url    panel address (or DOCKFLY_URL), e.g. https://dockfly.mydomain.com
  --token  API token (or DOCKFLY_TOKEN); create one in My account → API tokens
";

/// How many chunks of the upload wait for the network: the memory it holds is this times `CHUNK`.
const QUEUED_CHUNKS: usize = 8;
const CHUNK: usize = 64 << 10;

/// Command-line flags in Go's `flag` syntax: `-x v`, `--x v`, `--x=v`; parsing stops at the
/// first argument that is not a flag.
#[derive(Debug, Default)]
pub struct Flags {
    values: HashMap<String, String>,
    pub positional: Vec<String>,
}

impl Flags {
    pub fn parse(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Result<Flags, String> {
        let mut flags = Flags::default();
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            // A lone "-" is not a flag; "--" ends them.
            if !arg.starts_with('-') || arg == "-" {
                break;
            }
            i += 1;
            if arg == "--" {
                break;
            }
            let body = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')).unwrap_or(arg);
            if body.is_empty() || body.starts_with('-') || body.starts_with('=') {
                return Err(format!("bad flag syntax: {arg}"));
            }
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (body, None),
            };
            if bool_flags.contains(&name) {
                let v = match inline.as_deref() {
                    None => true,
                    Some("1" | "t" | "T" | "true" | "TRUE" | "True") => true,
                    Some("0" | "f" | "F" | "false" | "FALSE" | "False") => false,
                    Some(v) => return Err(format!("invalid boolean value {v:?} for -{name}")),
                };
                flags.values.insert(name.into(), v.to_string());
            } else if value_flags.contains(&name) {
                let v = match inline {
                    Some(v) => v,
                    None => {
                        let v = args.get(i).ok_or_else(|| format!("flag needs an argument: -{name}"))?;
                        i += 1;
                        v.clone()
                    }
                };
                flags.values.insert(name.into(), v);
            } else if name == "h" || name == "help" {
                return Err("help requested".into());
            } else {
                return Err(format!("flag provided but not defined: -{name}"));
            }
        }
        flags.positional = args[i..].to_vec();
        Ok(flags)
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn bool(&self, name: &str) -> bool {
        self.value(name) == Some("true")
    }
}

/// `dockfly deploy`: returns the exit code.
pub async fn deploy(args: Vec<String>, out: &mut (dyn Write + Send), err: &mut (dyn Write + Send)) -> i32 {
    deploy_with(args, |k| std::env::var(k).ok(), out, err).await
}

/// `deploy` with the environment given, so tests don't change the process's.
pub async fn deploy_with(
    mut args: Vec<String>,
    env: impl Fn(&str) -> Option<String> + Send,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> i32 {
    // The directory may come before or after the options.
    let mut dir = String::new();
    if args.first().is_some_and(|a| !a.starts_with('-')) {
        dir = args.remove(0);
    }
    let flags = match Flags::parse(&args, &["site", "url", "token"], &[]) {
        Ok(f) => f,
        Err(_) => {
            let _ = write!(err, "{USAGE}");
            return 2;
        }
    };
    if dir.is_empty() {
        dir = flags.positional.first().cloned().unwrap_or_default();
    }
    // A flag given empty stays empty; the variable is only the default.
    let pick = |flag: &str, var: &str| flags.value(flag).map(String::from).unwrap_or_else(|| env(var).unwrap_or_default());
    let (site, base, token) = (flags.value("site").unwrap_or_default().to_string(), pick("url", "DOCKFLY_URL"), pick("token", "DOCKFLY_TOKEN"));
    if dir.is_empty() || site.is_empty() || base.is_empty() || token.is_empty() {
        let _ = write!(err, "{USAGE}");
        return 2;
    }
    crate::install_crypto_provider();
    let http = match reqwest::Client::builder().timeout(Duration::from_secs(30 * 60)).build() {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "✘ {e}");
            return 1;
        }
    };
    let client = Client { base: base.trim_end_matches('/').to_string(), token, http };
    match client.deploy(&dir, &site, out).await {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(err, "✘ {e}");
            1
        }
    }
}

struct Client {
    base: String,
    token: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct Site {
    id: i64,
    name: String,
    #[serde(default)]
    domains: Vec<String>,
    #[serde(default)]
    ssl: bool,
}

#[derive(Deserialize)]
struct Deployment {
    id: i64,
    file_count: i64,
    total_bytes: i64,
}

impl Client {
    /// Sends the request and decodes the answer; an error status becomes the API's message.
    async fn send<T: serde::de::DeserializeOwned>(&self, req: reqwest::RequestBuilder) -> Result<T, String> {
        let resp = req
            .header("Authorization", format!("Bearer {}", self.token))
            .header("User-Agent", "dockfly-cli")
            .send()
            .await
            .map_err(|e| source_chain(&e))?;
        let status = resp.status();
        if status.as_u16() >= 300 {
            let mut resp = resp;
            let mut body = Vec::new();
            while body.len() < 1 << 20 {
                match resp.chunk().await {
                    Ok(Some(c)) => body.extend_from_slice(&c),
                    _ => break,
                }
            }
            #[derive(Deserialize)]
            struct ApiError {
                #[serde(default)]
                error: String,
            }
            let message = serde_json::from_slice::<ApiError>(&body).map(|e| e.error).unwrap_or_default();
            return Err(match message.is_empty() {
                true => format!("{} {}", status.as_u16(), status.canonical_reason().unwrap_or("")).trim_end().to_string(),
                false => message,
            });
        }
        resp.json().await.map_err(|e| source_chain(&e))
    }

    /// Looks the site up by name or by id.
    async fn find_site(&self, name_or_id: &str) -> Result<Site, String> {
        let list: Vec<Site> = self
            .send(self.http.get(format!("{}/api/sites", self.base)))
            .await
            .map_err(|e| format!("connecting to {}: {e}", self.base))?;
        let id = name_or_id.parse::<i64>().unwrap_or(0);
        list.into_iter()
            .find(|s| s.name == name_or_id || s.id == id)
            .ok_or_else(|| format!("there is no site called {name_or_id:?}"))
    }

    async fn deploy(&self, dir: &str, site_name: &str, out: &mut (dyn Write + Send)) -> Result<(), String> {
        let info = std::fs::metadata(dir).map_err(|e| format!("{dir}: {e}"))?;
        if !info.is_dir() {
            return Err(format!("{dir} is not a directory"));
        }
        let site = self.find_site(site_name).await?;
        let _ = writeln!(out, "▶ Uploading {dir} to {}…", site.name);

        // The files are streamed: no temporary .zip, and no site held in memory.
        let boundary = boundary();
        let (tx, rx) = mpsc::channel::<io::Result<Vec<u8>>>(QUEUED_CHUNKS);
        let walked = tokio::task::spawn_blocking({
            let (root, boundary) = (dir.to_string(), boundary.clone());
            move || {
                // The error goes into the body, which fails the request with it.
                if let Err(e) = write_form(Path::new(&root), &boundary, &tx) {
                    let _ = tx.blocking_send(Err(e));
                }
            }
        });
        let body = reqwest::Body::wrap_stream(futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) }));
        let req = self
            .http
            .post(format!("{}/api/sites/{}/deployments", self.base, site.id))
            .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
            .header("X-Dockfly-Upload", "1")
            .body(body);
        let sent = self.send::<Deployment>(req).await;
        // The walk ends with the body: it has stopped by now, or the request failed and drops it.
        drop(walked);
        let dep = sent?;
        let _ = writeln!(out, "✔ Deployment #{} published: {} files ({})", dep.id, dep.file_count, human_bytes(dep.total_bytes));
        if let Some(domain) = site.domains.first().filter(|d| !d.starts_with("*.")) {
            let scheme = if site.ssl { "https" } else { "http" };
            let _ = writeln!(out, "  {scheme}://{domain}");
        }
        Ok(())
    }
}

/// An error with the causes reqwest keeps in `source()`: its own text is only "error sending request".
fn source_chain(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        text = format!("{text}: {s}");
        source = s.source();
    }
    text
}

fn boundary() -> String {
    let mut raw = [0u8; 16];
    rand::fill(&mut raw[..]);
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

/// The files that must never be published.
fn skip(name: &str) -> bool {
    matches!(name, ".git" | ".DS_Store" | "Thumbs.db")
}

/// A value inside quotes in a part's header: quotes and backslashes are escaped (as Go's
/// `escapeQuotes`) and CR and LF, which would end the header, become `_`.
fn header_value(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\\' => "\\\\".to_string(),
            '"' => "\\\"".to_string(),
            '\r' | '\n' => "_".to_string(),
            c => c.to_string(),
        })
        .collect()
}

/// The regular files under `dir` in lexical order, as (path, name with `/` separators). Symbolic
/// links and anything else that is not a regular file or a directory stay out, as `.git` and the
/// other files `skip` names.
fn collect(dir: &Path, rel: &str, into: &mut Vec<(std::path::PathBuf, String)>) -> io::Result<()> {
    let mut entries = std::fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        if skip(&name) {
            continue;
        }
        let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        // `DirEntry::file_type` does not follow links.
        let kind = e.file_type()?;
        if kind.is_dir() {
            collect(&e.path(), &rel, into)?;
        } else if kind.is_file() {
            into.push((e.path(), rel));
        }
    }
    Ok(())
}

/// Writes the multipart body for `root` into `tx`, one part per regular file.
fn write_form(root: &Path, boundary: &str, tx: &mpsc::Sender<io::Result<Vec<u8>>>) -> io::Result<()> {
    let send = |chunk: Vec<u8>| tx.blocking_send(Ok(chunk)).map_err(|_| io::Error::other("the request ended"));
    let mut files = Vec::new();
    collect(root, "", &mut files)?;
    for (path, rel) in files {
        let base = rel.rsplit('/').next().unwrap_or(&rel);
        let head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file:{}\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
            header_value(&rel),
            header_value(base)
        );
        send(head.into_bytes())?;
        let mut f = std::fs::File::open(&path)?;
        loop {
            let mut buf = vec![0u8; CHUNK];
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            buf.truncate(n);
            send(buf)?;
        }
        send(b"\r\n".to_vec())?;
    }
    send(format!("--{boundary}--\r\n").into_bytes())
}

fn human_bytes(n: i64) -> String {
    match n {
        n if n >= 1 << 20 => format!("{:.1} MiB", n as f64 / (1 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1} KiB", n as f64 / (1 << 10) as f64),
        n => format!("{n} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_follow_go_syntax() {
        let f = Flags::parse(&args(&["--site", "web", "-url=http://x", "--insecure", "dir", "--late"]), &["site", "url"], &["insecure"]).unwrap();
        assert_eq!((f.value("site"), f.value("url"), f.bool("insecure"), f.bool("other")), (Some("web"), Some("http://x"), true, false));
        assert_eq!(f.positional, ["dir", "--late"]);
        let f = Flags::parse(&args(&["--insecure=false", "--", "--x"]), &[], &["insecure"]).unwrap();
        assert!(!f.bool("insecure"));
        assert_eq!(f.positional, ["--x"]);
        assert!(Flags::parse(&args(&["--nope"]), &[], &[]).is_err());
        assert!(Flags::parse(&args(&["--site"]), &["site"], &[]).is_err());
        assert!(Flags::parse(&args(&["-h"]), &["site"], &[]).is_err());
    }

    #[test]
    fn sizes_like_go() {
        assert_eq!(
            [0, 1023, 1024, 1536, 1 << 20, 3 << 19].map(human_bytes),
            ["0 B", "1023 B", "1.0 KiB", "1.5 KiB", "1.0 MiB", "1.5 MiB"]
        );
    }

    #[test]
    fn header_values_are_escaped() {
        assert_eq!(header_value("a\"b\\c\r\nd"), "a\\\"b\\\\c__d");
    }
}
