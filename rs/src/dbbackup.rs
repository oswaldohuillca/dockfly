//! Database backups and restores, taken inside the database containers (Go's `internal/dbbackup`).
//!
//! The backup is taken with the engine's own tool inside the app's container (`pg_dumpall`,
//! `mysqldump`, `redis-cli`), compressed into a private temporary file and moved to the configured
//! storage. A dump is a secret: it never goes to a log or an error, and its temporary file is
//! deleted when the backup ends, whatever the result.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{anyhow, bail};
use axum::body::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::future::BoxFuture;
use futures_util::{StreamExt, stream};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio_util::io::{StreamReader, SyncIoBridge};
use tokio_util::sync::CancellationToken;

use crate::docker::Docker;
use crate::objstore;
use crate::store::{self, Store, TRIGGER_MANUAL};

/// The Docker an app runs on.
pub type DockerFor = Arc<dyn Fn(&store::App) -> Option<Docker> + Send + Sync>;
/// The backup storage configured right now (it can change).
pub type StorageFor = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Arc<dyn objstore::Store>>> + Send + Sync>;
/// Called, in a task of its own, when each backup finishes (notifications, phase 5).
pub type OnFinish = Arc<dyn Fn(store::App, store::DBBackup) -> BoxFuture<'static, ()> + Send + Sync>;

pub const POSTGRES: &str = "postgres";
pub const MYSQL: &str = "mysql";
pub const REDIS: &str = "redis";

/// How long a backup or a restore may take.
const TIME_LIMIT: Duration = Duration::from_secs(2 * 3600);
/// How much of a command's error output explains a failure.
const STDERR_LIMIT: usize = 4096;

/// The database engine an image runs (`postgres`, `mysql`, `redis`), or `""`.
pub fn engine(image: &str) -> &'static str {
    let mut name = image.to_lowercase();
    if let Some(i) = name.rfind('@') {
        name.truncate(i);
    }
    if let Some(i) = name.rfind(':') {
        // A colon before the last slash is a registry's port.
        if name.rfind('/').is_none_or(|slash| i > slash) {
            name.truncate(i);
        }
    }
    let name = &name[name.rfind('/').map_or(0, |i| i + 1)..];
    match name {
        "postgres" | "postgresql" | "postgis" | "timescaledb" => POSTGRES,
        n if n.starts_with("pgvector") => POSTGRES,
        "mysql" | "mariadb" | "percona-server" => MYSQL,
        "redis" | "valkey" | "redis-stack-server" => REDIS,
        _ => "",
    }
}

fn sh(script: &str) -> Vec<String> {
    ["sh", "-c", script].map(String::from).to_vec()
}

/// Dumps the whole database to standard output. It uses the environment variables the official
/// image created the user with.
fn dump_command(engine: &str) -> Option<Vec<String>> {
    Some(sh(match engine {
        POSTGRES => r#"exec pg_dumpall --clean --if-exists -U "${POSTGRES_USER:-postgres}""#,
        MYSQL => {
            r#"D=mysqldump; command -v mariadb-dump >/dev/null && D=mariadb-dump
export MYSQL_PWD="${MARIADB_ROOT_PASSWORD:-$MYSQL_ROOT_PASSWORD}"
exec "$D" -uroot --all-databases --single-transaction --routines --events --triggers"#
        }
        REDIS => {
            r#"F=/tmp/dockfly-$$.rdb
redis-cli ${REDIS_PASSWORD:+-a "$REDIS_PASSWORD" --no-auth-warning} --rdb "$F" >&2 && cat "$F"; S=$?; rm -f "$F"; exit $S"#
        }
        _ => return None,
    }))
}

/// Reads a dump from standard input (`None` if the engine cannot be restored while running).
fn restore_command(engine: &str) -> Option<Vec<String>> {
    // ON_ERROR_STOP=0: `pg_dumpall --clean` always tries to drop and create the role it connects
    // with, and that fails harmlessly.
    Some(sh(match engine {
        POSTGRES => r#"exec psql -q -v ON_ERROR_STOP=0 -U "${POSTGRES_USER:-postgres}" -d postgres"#,
        MYSQL => {
            r#"C=mysql; command -v mariadb >/dev/null && C=mariadb
export MYSQL_PWD="${MARIADB_ROOT_PASSWORD:-$MYSQL_ROOT_PASSWORD}"
exec "$C" -uroot"#
        }
        _ => return None,
    }))
}

/// Whether Dockfly knows how to restore that engine (Redis needs the server stopped to swap its
/// file: it is restored by hand).
pub fn can_restore(engine: &str) -> bool {
    restore_command(engine).is_some()
}

fn extension(engine: &str) -> &'static str {
    if engine == REDIS { "rdb.gz" } else { "sql.gz" }
}

/// Why a backup or a restore did not start (or, for a restore, did not finish).
#[derive(Debug)]
pub enum StartError {
    /// The app already has a backup or a restore under way.
    Busy,
    /// Anything else, with Go's text.
    Other(String),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartError::Busy => f.write_str("this database already has a backup or a restore under way"),
            StartError::Other(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for StartError {}

/// Holds an app's slot (one backup or restore at a time) until it is dropped.
struct Lease {
    manager: Arc<Manager>,
    app_id: i64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.manager.running.lock().unwrap().remove(&self.app_id);
    }
}

/// Marks a backup row failed if it is dropped before `disarm`: a panic or a cancelled task must
/// not leave it `running`.
struct FailOnDrop {
    store: Arc<Store>,
    row: Option<store::DBBackup>,
}

impl FailOnDrop {
    fn new(store: Arc<Store>, row: &store::DBBackup) -> Self {
        FailOnDrop { store, row: Some(row.clone()) }
    }

    fn disarm(&mut self) {
        self.row = None;
    }
}

impl Drop for FailOnDrop {
    fn drop(&mut self) {
        let (Some(mut b), Ok(rt)) = (self.row.take(), tokio::runtime::Handle::try_current()) else { return };
        let store = self.store.clone();
        rt.spawn(async move {
            b.status = store::DB_BACKUP_FAILED.into();
            b.error = "the backup stopped unexpectedly".into();
            let _ = store.finish_db_backup(&mut b).await;
        });
    }
}

/// A file in the temporary folder, deleted when it is dropped.
struct TmpFile(PathBuf);

impl Drop for TmpFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A new file `dbbackup-<random>.gz`, 0600, in `dir` (made 0700 if needed).
fn create_tmp(dir: &Path) -> io::Result<(TmpFile, std::fs::File)> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    loop {
        let mut raw = [0u8; 8];
        rand::fill(&mut raw[..]);
        let name: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let path = dir.join(format!("dbbackup-{name}.gz"));
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(f) => return Ok((TmpFile(path), f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Keeps the beginning of a command's error output, to explain a failure.
#[derive(Default)]
struct Head(Vec<u8>);

impl Head {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0).trim().to_string()
    }
}

impl AsyncWrite for Head {
    fn poll_write(mut self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let room = STDERR_LIMIT.saturating_sub(self.0.len());
        self.0.extend_from_slice(&buf[..buf.len().min(room)]);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Compresses everything `src` yields into `file` and returns the compressed size.
fn gzip_to(mut src: impl Read, file: std::fs::File) -> io::Result<u64> {
    let mut enc = GzEncoder::new(file, Compression::default());
    io::copy(&mut src, &mut enc)?;
    let mut file = enc.finish()?;
    file.flush()?;
    Ok(file.metadata()?.len())
}

/// The decompressed bytes of a backup. A read that fails midway (a damaged or truncated file)
/// reaches the reader as an error, so a cut-off backup is never taken as complete. A file that is
/// not gzip at all fails here, before anything is run.
async fn gunzip(src: Box<dyn AsyncRead + Send + Unpin>) -> io::Result<impl AsyncRead + Send + Unpin> {
    let (tx, mut rx) = mpsc::channel::<io::Result<Bytes>>(4);
    let src = SyncIoBridge::new(src);
    tokio::task::spawn_blocking(move || {
        let mut dec = flate2::read::MultiGzDecoder::new(src);
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match dec.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(Ok(Bytes::copy_from_slice(&buf[..n]))).is_err() {
                        break; // nobody reads any more
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });
    let first = match rx.recv().await {
        Some(first) => first?,
        None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "it holds no data")),
    };
    let rest = stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });
    Ok(StreamReader::new(Box::pin(stream::once(std::future::ready(Ok::<Bytes, io::Error>(first))).chain(rest))))
}

pub struct Manager {
    store: Arc<Store>,
    docker_for: DockerFor,
    storage: StorageFor,
    tmp_dir: PathBuf,
    /// Apps with a backup or a restore under way.
    running: Mutex<HashSet<i64>>,
    on_finish: OnceLock<OnFinish>,
    /// Set by `shutdown`: running backups stop and no new one starts.
    stopping: CancellationToken,
    /// How many backups run right now, for `shutdown` to wait on.
    active: watch::Sender<usize>,
}

/// Counts a running backup until it is dropped.
struct Active(Arc<Manager>);

impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.send_modify(|n| *n -= 1);
    }
}

impl Manager {
    pub fn new(store: Arc<Store>, docker_for: DockerFor, storage: StorageFor, tmp_dir: PathBuf) -> Manager {
        Manager {
            store,
            docker_for,
            storage,
            tmp_dir,
            running: Mutex::default(),
            on_finish: OnceLock::new(),
            stopping: CancellationToken::new(),
            active: watch::Sender::new(0),
        }
    }

    /// Stops the running backups and waits until each is recorded as failed and its temporary
    /// file deleted. Restores, jobs and lifecycle operations are not waited for: they are cut when
    /// the process exits, as in Go.
    pub async fn shutdown(&self) {
        self.stopping.cancel();
        let _ = self.active.subscribe().wait_for(|n| *n == 0).await;
    }

    /// Sets what is called when a backup finishes (once; the notifications of phase 5).
    pub fn set_on_finish(&self, f: OnFinish) {
        let _ = self.on_finish.set(f);
    }

    fn lock(self: &Arc<Self>, app_id: i64) -> Option<Lease> {
        self.running.lock().unwrap().insert(app_id).then(|| Lease { manager: self.clone(), app_id })
    }

    fn docker(&self, app: &store::App) -> anyhow::Result<Docker> {
        (self.docker_for)(app).ok_or_else(|| anyhow!("Docker is not available"))
    }

    /// An app's running container.
    async fn container(&self, app: &store::App) -> anyhow::Result<String> {
        if app.source == store::APP_SOURCE_COMPOSE {
            bail!("automatic backups are for apps from an image (postgres, mysql, redis…)");
        }
        let Some(deployment) = app.current_deployment_id.filter(|_| !app.stopped) else {
            bail!("the database is not running");
        };
        match self.store.get_app_deployment(deployment).await? {
            Some(d) => Ok(d.container),
            None => bail!("not found"),
        }
    }

    /// Creates the backup and takes it in the background. Returns the record (running).
    pub async fn start(self: &Arc<Self>, app: &store::App, trigger: &str) -> Result<store::DBBackup, StartError> {
        let engine = engine(&app.image);
        if engine.is_empty() {
            return Err(StartError::Other(format!("{} is not a known database (postgres, mysql, mariadb, redis)", app.image)));
        }
        self.container(app).await.map_err(|e| StartError::Other(e.to_string()))?;
        let lease = self.lock(app.id).ok_or(StartError::Busy)?;
        // Counted before `stopping` is read: `shutdown` cancels and then waits, so it either waits
        // for this backup or this backup sees it stopping.
        self.active.send_modify(|n| *n += 1);
        let active = Active(self.clone());
        if self.stopping.is_cancelled() {
            return Err(StartError::Other("Dockfly is stopping".into()));
        }
        let mut b = store::DBBackup {
            app_id: app.id,
            status: store::DB_BACKUP_RUNNING.into(),
            trigger: trigger.into(),
            engine: engine.into(),
            ..Default::default()
        };
        self.store.create_db_backup(&mut b).await.map_err(|e| StartError::Other(e.to_string()))?;
        // The running backup works on its own copy of the record: the one returned is serialized by
        // the caller at the same time.
        let (manager, app, mut work) = (self.clone(), app.clone(), b.clone());
        tokio::spawn(async move {
            let (_lease, _active) = (lease, active);
            manager.run_backup(&app, &mut work).await;
        });
        Ok(b)
    }

    async fn run_backup(self: &Arc<Self>, app: &store::App, b: &mut store::DBBackup) {
        let mut guard = FailOnDrop::new(self.store.clone(), b);
        // Dropping the dump on a shutdown deletes its temporary file before the row is recorded.
        let result = tokio::select! {
            r = tokio::time::timeout(TIME_LIMIT, self.backup(app, b)) => match r {
                Ok(r) => r,
                Err(_) => Err(anyhow!("it took more than 2 hours")),
            },
            () = self.stopping.cancelled() => Err(anyhow!("interrupted: Dockfly restarted")),
        };
        match result {
            Ok(()) => b.status = store::DB_BACKUP_SUCCESS.into(),
            Err(e) => {
                b.status = store::DB_BACKUP_FAILED.into();
                b.error = e.to_string();
                tracing::warn!(app = %app.name, error = %e, "database backup failed");
            }
        }
        if let Err(e) = self.store.finish_db_backup(b).await {
            tracing::error!(app = %app.name, error = %e, "saving the backup result");
        }
        guard.disarm();
        if b.status == store::DB_BACKUP_SUCCESS {
            self.prune(app).await;
        }
        if let Some(f) = self.on_finish.get() {
            tokio::spawn(f(app.clone(), b.clone()));
        }
    }

    /// Dumps the database into a compressed temporary file and stores it. Sets the location, key
    /// and size of `b`.
    async fn backup(&self, app: &store::App, b: &mut store::DBBackup) -> anyhow::Result<()> {
        let container = self.container(app).await?;
        let storage = (self.storage)().await?;
        let docker = self.docker(app)?;
        let Some(dump) = dump_command(&b.engine) else { bail!("{} is not a known database", b.engine) };
        // It is dumped to a compressed temporary file: S3 needs to know the size, and this way a
        // failed upload does not keep the database locked meanwhile.
        let dir = self.tmp_dir.clone();
        let (tmp, file) = tokio::task::spawn_blocking(move || create_tmp(&dir)).await??;

        let (mut out, dump_stream) = tokio::io::duplex(64 << 10);
        let compress = tokio::task::spawn_blocking({
            let src = SyncIoBridge::new(dump_stream);
            move || gzip_to(src, file)
        });
        let mut stderr = Head::default();
        let ran = docker.exec_stream(&container, &dump, None::<tokio::io::Empty>, &mut out, &mut stderr).await;
        drop(out); // the compressor sees the end of the dump
        let compressed = compress.await;
        // The compression failing (a full disk) is the real cause of the dump's write failing.
        let compressed = match compressed {
            Ok(Ok(size)) => size,
            Ok(Err(e)) => bail!("compressing the dump: {e}"),
            Err(e) => bail!("compressing the dump: {e}"),
        };
        let code = ran.map_err(|e| anyhow!("running the dump: {e}"))?;
        if code != 0 {
            bail!("the dump exited with code {code}: {}", stderr.text());
        }
        let size = compressed;
        if size < 64 {
            bail!("the dump is empty");
        }
        // With the ID: two backups in the same second do not clobber each other.
        let key = format!(
            "{0}/{0}-{1}-{2}.{3}",
            app.name,
            b.created_at.0.format("%Y%m%d-%H%M%S"),
            b.id,
            extension(&b.engine)
        );
        let file = tokio::fs::File::open(&tmp.0).await?;
        storage.put(&key, file, size).await.map_err(|e| anyhow!("uploading the backup to {}: {e}", storage.describe()))?;
        (b.location, b.object_key, b.size) = (storage.describe(), key, size as i64);
        Ok(())
    }

    /// Deletes the backups the policy leaves over.
    async fn prune(&self, app: &store::App) {
        let Ok(policy) = self.store.get_db_backup_policy(app.id).await else { return };
        if policy.keep < 1 {
            return;
        }
        let Ok(list) = self.store.list_db_backups(app.id).await else { return };
        let mut kept = 0;
        for b in list.iter().filter(|b| b.status == store::DB_BACKUP_SUCCESS) {
            kept += 1;
            if kept <= policy.keep {
                continue;
            }
            if let Err(e) = self.delete(b).await {
                tracing::warn!(app = %app.name, backup = b.id, error = %e, "deleting an old backup");
            }
        }
        // Failures are only kept to be looked at: the last 20 are enough.
        for b in list.iter().filter(|b| b.status == store::DB_BACKUP_FAILED).skip(20) {
            let _ = self.store.delete_db_backup(b.id).await;
        }
    }

    /// Deletes a backup and its file.
    pub async fn delete(&self, b: &store::DBBackup) -> anyhow::Result<()> {
        if !b.object_key.is_empty() {
            let storage = (self.storage)().await?;
            if storage.describe() == b.location {
                if let Err(e) = storage.delete(&b.object_key).await {
                    if e.downcast_ref::<objstore::NotFound>().is_none() {
                        return Err(e);
                    }
                }
            }
        }
        Ok(self.store.delete_db_backup(b.id).await?)
    }

    /// Opens a backup (still compressed) to download it.
    pub async fn open(&self, b: &store::DBBackup) -> anyhow::Result<Box<dyn AsyncRead + Send + Unpin>> {
        if b.status != store::DB_BACKUP_SUCCESS {
            bail!("this backup did not finish successfully");
        }
        let storage = (self.storage)().await?;
        if storage.describe() != b.location {
            bail!("the backup is in {}, which is no longer the configured storage", b.location);
        }
        storage.get(&b.object_key).await
    }

    /// Loads a backup into the app's database (replacing its data). First it backs up what is
    /// there, in case it has to be rolled back. It runs in a task of its own: a restore cut off
    /// halfway leaves the database half written, so it does not stop because the browser closed
    /// the request.
    pub async fn restore(self: &Arc<Self>, app: &store::App, b: &store::DBBackup) -> Result<(), StartError> {
        let Some(command) = restore_command(&b.engine) else {
            return Err(StartError::Other(format!(
                "{} backups are restored by hand: download it and follow the engine's guide",
                b.engine
            )));
        };
        let lease = self.lock(app.id).ok_or(StartError::Busy)?;
        let (manager, app, b) = (self.clone(), app.clone(), b.clone());
        let task = tokio::spawn(async move {
            let _lease = lease;
            match tokio::time::timeout(TIME_LIMIT, manager.restore_locked(&app, &b, &command)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow!("the restore took more than 2 hours")),
            }
        });
        match task.await {
            Ok(r) => r.map_err(|e| StartError::Other(e.to_string())),
            Err(e) => Err(StartError::Other(format!("the restore stopped: {e}"))),
        }
    }

    async fn restore_locked(&self, app: &store::App, b: &store::DBBackup, command: &[String]) -> anyhow::Result<()> {
        let container = self.container(app).await?;
        let kind = engine(&app.image);
        if kind != b.engine {
            bail!("this backup is from a {} database, but the app runs {}", b.engine, if kind.is_empty() { "something else" } else { kind });
        }
        // Checked before anything is touched: a backup that cannot be read must not cost a safety backup.
        let stored = self.open(b).await?;
        // No prune: it could delete the very backup about to be restored.
        let mut safety = store::DBBackup {
            app_id: app.id,
            status: store::DB_BACKUP_RUNNING.into(),
            trigger: TRIGGER_MANUAL.into(),
            engine: b.engine.clone(),
            ..Default::default()
        };
        self.store.create_db_backup(&mut safety).await?;
        let mut guard = FailOnDrop::new(self.store.clone(), &safety);
        let taken = self.backup(app, &mut safety).await;
        guard.disarm();
        if let Err(e) = taken {
            safety.status = store::DB_BACKUP_FAILED.into();
            safety.error = e.to_string();
            let _ = self.store.finish_db_backup(&mut safety).await;
            bail!("the current data could not be backed up first, so nothing is restored: {e}");
        }
        safety.status = store::DB_BACKUP_SUCCESS.into();
        self.store.finish_db_backup(&mut safety).await?;

        let docker = self.docker(app)?;
        let dump = gunzip(stored).await.map_err(|e| anyhow!("the backup is damaged: {e}"))?;
        let mut stderr = Head::default();
        let mut sink = tokio::io::sink();
        let code = docker
            .exec_stream(&container, command, Some(dump), &mut sink, &mut stderr)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        if code != 0 {
            bail!("the restore exited with code {code}: {}", stderr.text());
        }
        Ok(())
    }

    /// Cleans up what a crash left: the dumps in the temporary folder (secrets nobody would
    /// delete) and the backups recorded as running. Awaited at startup, before the API serves.
    pub async fn recover(&self) {
        let dir = self.tmp_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().starts_with("dbbackup-") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        })
        .await;
        if let Err(e) = self.store.fail_running_db_backups().await {
            tracing::error!(error = %e, "checking interrupted backups");
        }
    }

    /// Takes the scheduled backups: every minute it checks which databases are due. Runs until
    /// its task is dropped.
    pub async fn run(self: Arc<Self>) {
        let mut every_minute = tokio::time::interval(Duration::from_secs(60));
        every_minute.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every_minute.tick().await;
            self.tick_at(Utc::now()).await;
        }
    }

    /// Starts the backups that are due at `now`.
    pub async fn tick_at(self: &Arc<Self>, now: DateTime<Utc>) {
        let Ok(policies) = self.store.enabled_db_backup_policies().await else { return };
        for p in policies {
            let Ok(last) = self.store.last_db_backup(p.app_id).await else { continue };
            let mut interval = TimeDelta::try_hours(p.interval_hours.max(1)).unwrap_or(TimeDelta::MAX);
            // After a failure it retries in an hour, not on the next minute.
            if last.as_ref().is_some_and(|l| l.status == store::DB_BACKUP_FAILED) {
                interval = interval.min(TimeDelta::hours(1));
            }
            if last.as_ref().is_some_and(|l| l.status == store::DB_BACKUP_RUNNING || now - l.created_at.0 < interval) {
                continue;
            }
            let Ok(Some(app)) = self.store.get_app(p.app_id).await else { continue };
            if app.stopped || app.current_deployment_id.is_none() {
                continue; // stopped: it will be backed up once it runs again
            }
            if self.stopping.is_cancelled() {
                return;
            }
            match self.start(&app, "schedule").await {
                Ok(_) | Err(StartError::Busy) => {}
                Err(e) => tracing::warn!(app = %app.name, error = %e, "could not start the scheduled backup"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_of_an_image() {
        for (image, want) in [
            ("postgres:17", POSTGRES),
            ("postgres", POSTGRES),
            ("docker.io/library/postgres:16", POSTGRES),
            ("postgis/postgis:16-3.4", POSTGRES),
            ("pgvector/pgvector:pg17", POSTGRES),
            ("bitnami/postgresql:latest", POSTGRES),
            ("mysql:8.4", MYSQL),
            ("mariadb:11@sha256:abc", MYSQL),
            ("redis:7-alpine", REDIS),
            ("valkey/valkey:8", REDIS),
            ("registry.example.com:5000/redis", REDIS),
            ("nginx:alpine", ""),
            ("ghcr.io/user/postgres-backup", ""),
        ] {
            assert_eq!(engine(image), want, "{image}");
        }
    }

    #[test]
    fn what_can_be_restored() {
        assert!(can_restore(POSTGRES) && can_restore(MYSQL));
        assert!(!can_restore(REDIS) && !can_restore(""));
        assert!(dump_command("").is_none() && dump_command(REDIS).is_some());
    }

    #[test]
    fn error_output_is_cut() {
        use tokio::io::AsyncWriteExt;
        let mut h = Head::default();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            h.write_all(&vec![b'a'; 3000]).await.unwrap();
            h.write_all(&vec![b'b'; 3000]).await.unwrap();
        });
        assert_eq!(h.0.len(), STDERR_LIMIT);
        assert!(h.text().ends_with("bb"));
    }
}
