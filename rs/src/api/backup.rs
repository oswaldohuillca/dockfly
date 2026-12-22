//! The full backup download and the restore upload (Go's `api/backup.go`).

use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::multipart::Field;
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::json;
use tokio::sync::mpsc;

use super::AppState;
use super::auth_layer::{ADMIN, ROLE_FORBIDDEN, session_user};
use super::errors::{ApiError, UNAUTHENTICATED, internal};
use super::middleware::is_multipart_upload;
use super::session::check_password_blocking;
use super::two_factor::WRONG_PASSWORD;
use super::upload::{Feed, SharedBody, drain};
use crate::backup::crypto::{self, EncryptWriter};
use crate::backup::{self, Manifest, Snapshot, StageError};
use crate::store::go_time::rfc3339;

/// A backup carries the published sites: it can weigh a lot more than a normal upload.
const MAX_BACKUP_BYTES: usize = 10 << 30;
/// How many pieces of a backup wait between the blocking side and the network.
const PIPE_DEPTH: usize = 4;

const BACKUP_MULTIPART: ApiError = ApiError::new(
    StatusCode::BAD_REQUEST,
    "backup_multipart_required",
    "The backup must be sent as multipart/form-data",
);
const BACKUP_MISSING: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "backup_missing", "No backup was received");
const BACKUP_UPLOAD: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "backup_upload_failed", "Couldn't read the upload: {detail}");
const BACKUP_INVALID: ApiError = ApiError::new(StatusCode::BAD_REQUEST, "backup_invalid", "Invalid backup: {detail}");
const BACKUP_ENCRYPTED: ApiError =
    ApiError::new(StatusCode::BAD_REQUEST, "backup_encrypted", "This backup is encrypted: enter its password");
/// Go's `errSetupToken` (session.rs keeps its own copy private).
const SETUP_TOKEN_INVALID: ApiError = ApiError::new(
    StatusCode::FORBIDDEN,
    "setup_token_invalid",
    "Wrong setup code: find it in Dockfly's logs (docker logs dockfly) or in /data/setup-token",
);

pub fn routes() -> Router<AppState> {
    Router::new().route("/backup", get(download))
}

/// The whole installation as a .tar.gz, encrypted when `X-Backup-Password` comes (a header, not
/// the URL, which would end up in the logs).
async fn download(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    // Its raw bytes are the key's input, as Go's.
    let password = headers.get("x-backup-password").map(|v| v.as_bytes().to_vec()).unwrap_or_default();
    let mut name = format!("dockfly-backup-{}.tar.gz", Utc::now().format("%Y%m%d-%H%M"));
    let mut ctype = "application/gzip";
    if !password.is_empty() {
        name.push_str(".enc");
        ctype = "application/octet-stream";
    }
    // Before any header: a failure here is still a plain 500.
    let snap = Snapshot::new(&st.config.data_dir).map_err(internal)?;
    st.store.snapshot(snap.path()).await.map_err(|e| internal(format!("copying the database: {e}")))?;

    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(PIPE_DEPTH);
    let data_dir = st.config.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        produce(tx, move |out| {
            let result = write_backup(snap.path(), &data_dir, &password, out);
            drop(snap); // the database copy goes now, whatever happened
            result
        })
    });
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let disposition = format!(r#"attachment; filename="{name}""#);
    Ok(([(header::CONTENT_TYPE, ctype.to_string()), (header::CONTENT_DISPOSITION, disposition)], body).into_response())
}

/// Runs `write` into the body. Its error, or its panic, ends the body with an error, so the
/// connection is cut instead of a truncated download looking complete. Blocking.
fn produce(tx: mpsc::Sender<io::Result<Bytes>>, write: impl FnOnce(Pipe) -> io::Result<()>) {
    let out = Pipe(tx.clone());
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| write(out)))
        .unwrap_or_else(|_| Err(io::Error::other("creating the backup panicked")));
    if let Err(e) = result {
        // The headers went out already: the download is cut short.
        tracing::error!(error = %e, "creating backup");
        let _ = tx.blocking_send(Err(e));
    }
}

/// Blocking: the backup through the encryption when there is a password.
fn write_backup(snapshot: &Path, data_dir: &Path, password: &[u8], out: Pipe) -> io::Result<()> {
    let version = option_env!("DOCKFLY_VERSION").unwrap_or("dev");
    let mut out = BufWriter::with_capacity(64 << 10, out);
    if password.is_empty() {
        backup::create(snapshot, data_dir, version, &mut out)?;
    } else {
        let mut enc = EncryptWriter::new(&mut out, password)?;
        backup::create(snapshot, data_dir, version, &mut enc)?;
        enc.finish()?;
    }
    out.flush()
}

/// The blocking end of a download: each write is a piece of the response body.
struct Pipe(mpsc::Sender<io::Result<Bytes>>);

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(buf)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the download was interrupted"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The blocking end of an upload: reads what the request handler passes on.
struct Inlet {
    rx: mpsc::Receiver<io::Result<Bytes>>,
    chunk: Bytes,
}

impl Read for Inlet {
    fn read(&mut self, p: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.rx.blocking_recv() {
                Some(chunk) => self.chunk = chunk?,
                None => return Ok(0),
            }
        }
        let n = p.len().min(self.chunk.len());
        p[..n].copy_from_slice(&self.chunk.split_to(n));
        Ok(n)
    }
}

/// `POST /backup/restore`, public (mounted with login's rate limit): stages a backup and restarts
/// Dockfly to apply it. On a fresh install (no users) no session is needed, but the setup code
/// is: that way a migration starts from the welcome screen.
pub async fn restore(State(st): State<AppState>, req: Request) -> Result<Response, ApiError> {
    let (parts, body) = req.into_parts();
    let body: SharedBody = Arc::new(Mutex::new(body.into_data_stream()));
    let result = receive(&st, parts, &body).await;
    if result.is_err() {
        drain(&body).await;
    }
    result
}

async fn receive(st: &AppState, parts: Parts, body: &SharedBody) -> Result<Response, ApiError> {
    // It replaces the database and the keys: once there are users, only an administrator with a
    // panel session (not an API token), typing their password again.
    let admin = if st.store.count_users().await.map_err(internal)? > 0 {
        let user = session_user(st, &parts.headers).await?.ok_or(UNAUTHENTICATED)?;
        if user.role != ADMIN {
            return Err(ROLE_FORBIDDEN);
        }
        Some(user)
    } else {
        None
    };
    // multer only gets the body a chunk at a time, and a part's headers have a limit: memory
    // stays small before the password or the setup code is checked.
    let feed = Feed::new();
    let mut req = Request::from_parts(parts, Body::from_stream(feed.stream(body)));
    if !is_multipart_upload(&req) {
        return Err(BACKUP_MULTIPART);
    }
    DefaultBodyLimit::max(MAX_BACKUP_BYTES).apply(&mut req);
    let mut form = Multipart::from_request(req, &()).await.map_err(|_| BACKUP_MULTIPART)?;
    // The confirmation fields come before the file; what comes after it is never read.
    let (mut password, mut setup_token, mut enc_password) = (Vec::new(), Vec::new(), Vec::new());
    loop {
        let mut field = match feed.part(&mut form).await {
            Ok(Some(field)) => field,
            Ok(None) => return Err(BACKUP_MISSING),
            Err(e) => return Err(BACKUP_UPLOAD.with("detail", e.body_text())),
        };
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "password" => password = small_field(&feed, field).await,
            "setup_token" => setup_token = small_field(&feed, field).await,
            "encryption_password" => enc_password = small_field(&feed, field).await,
            "backup" => {
                if let Some(u) = &admin {
                    let password = String::from_utf8_lossy(&password).into_owned();
                    if !check_password_blocking(u.password_hash.clone(), password).await {
                        return Err(WRONG_PASSWORD);
                    }
                } else if !st.check_setup_token(&String::from_utf8_lossy(&setup_token)) {
                    return Err(SETUP_TOKEN_INVALID);
                }
                let m = stage_upload(st, &feed, field, enc_password).await?;
                tracing::warn!(created = %rfc3339(m.created_at.0), version = %m.dockfly, "backup staged: Dockfly is restarting to apply it");
                // The response goes out before the restart.
                let restart = st.restart.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    restart.cancel();
                });
                let message = format!(
                    "Backup from {} staged. Dockfly is restarting to apply it.",
                    m.created_at.0.format("%d/%m/%Y %H:%M")
                );
                return Ok((StatusCode::ACCEPTED, Json(json!({"created_at": m.created_at, "message": message}))).into_response());
            }
            // Read through, so the next part's headers start from a clean budget.
            _ => while let Ok(Some(_)) = feed.chunk(&mut field).await {},
        }
    }
}

/// A confirmation field: its first KiB, as Go (the rest is read and dropped).
async fn small_field(feed: &Feed, mut field: Field<'_>) -> Vec<u8> {
    let mut v = Vec::new();
    while let Ok(Some(chunk)) = feed.chunk(&mut field).await {
        let room = 1024usize.saturating_sub(v.len());
        v.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    v
}

/// Passes the file part to `stage` on the blocking pool, decrypting it on the way if it is
/// encrypted. Only one piece at a time waits between both sides.
async fn stage_upload(st: &AppState, feed: &Feed, mut field: Field<'_>, enc_password: Vec<u8>) -> Result<Manifest, ApiError> {
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(PIPE_DEPTH);
    let data_dir = st.config.data_dir.clone();
    let inlet = Inlet { rx, chunk: Bytes::new() };
    let staging = tokio::task::spawn_blocking(move || stage_blocking(inlet, &data_dir, &enc_password));
    let pump = async move {
        loop {
            let item = match feed.chunk(&mut field).await {
                Ok(Some(chunk)) => Ok(chunk),
                Ok(None) => break,
                Err(e) => Err(io::Error::other(e.body_text())),
            };
            let failed = item.is_err();
            // A closed channel: `stage` is done and the rest is not needed.
            if tx.send(item).await.is_err() || failed {
                break;
            }
        }
    };
    let ((), staged) = tokio::join!(pump, staging);
    staged.map_err(internal)?
}

fn stage_blocking(r: Inlet, data_dir: &Path, enc_password: &[u8]) -> Result<Manifest, ApiError> {
    let (encrypted, rest) = crypto::is_encrypted(r).map_err(|e| BACKUP_UPLOAD.with("detail", e))?;
    let staged = if encrypted {
        // Decrypted on the fly with the encryption password (not the admin's).
        if enc_password.is_empty() {
            return Err(BACKUP_ENCRYPTED);
        }
        let plain = crypto::decrypt_reader(rest, enc_password).map_err(|e| BACKUP_INVALID.with("detail", e))?;
        backup::stage(plain, data_dir)
    } else {
        backup::stage(rest, data_dir)
    };
    staged.map_err(|e| match e {
        StageError::Invalid(detail) => BACKUP_INVALID.with("detail", detail),
        StageError::Io(e) => internal(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_cuts_the_download() {
        let (tx, mut rx) = mpsc::channel(PIPE_DEPTH);
        produce(tx, |mut out| {
            out.write_all(b"start")?;
            panic!("boom");
        });
        assert_eq!(&rx.try_recv().unwrap().unwrap()[..], b"start");
        assert!(rx.try_recv().unwrap().is_err(), "the body ends with an error");
        assert!(rx.try_recv().is_err(), "nothing after it");
    }
}
