//! Backups of the whole installation and their restore (Go's `internal/backup`): database,
//! keys, published sites and certificates, as a .tar.gz.

pub mod crypto;

use std::cell::Cell;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chrono::Utc;
use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use tar::{EntryType, Header};

use crate::store::go_time::GoTime;

/// Version of the backup format, bumped whenever the layout changes.
pub const VERSION: i64 = 1;

const MANIFEST: &str = "dockfly-backup.json";
/// A validated backup, applied at the next start.
const PENDING: &str = "restore-pending";
const STAGING: &str = ".restore-staging";
/// Records, inside the pending folder, which folder keeps the replaced data.
const KEEP_MARKER: &str = ".keep";
/// Written once everything was set aside; from then on, what is in `<data>` is the restored data.
const ASIDE_DONE: &str = ".aside-done";
/// A backup that unpacks to more than 10 GiB is taken for a tar bomb.
const MAX_RESTORE_BYTES: u64 = 10 << 30;

/// What under the data folder is part of the backup; the rest (build logs, temporary files) is
/// regenerated. `acme-account.json` is Rust's ACME account: Go has none and skips it on restore.
const FILES: [&str; 4] = ["secret.key", "encryption.key", "traefik/acme.json", "acme-account.json"];
const DIRS: [&str; 2] = ["sites", "db-backups"];

/// Describes a backup.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub version: i64,
    pub created_at: GoTime,
    /// The Dockfly version that made it.
    pub dockfly: String,
}

#[derive(Debug)]
pub enum StageError {
    /// Not a usable backup; the text is Go's detail.
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StageError::Invalid(detail) => write!(f, "invalid backup: {detail}"),
            StageError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for StageError {}

impl From<io::Error> for StageError {
    fn from(e: io::Error) -> Self {
        StageError::Io(e)
    }
}

fn invalid(detail: impl ToString) -> StageError {
    StageError::Invalid(detail.to_string())
}

/// Where the database snapshot of a backup goes: a fresh name in `<data>/tmp` (0700). The file
/// is removed when this is dropped, whatever happened.
pub struct Snapshot(PathBuf);

impl Snapshot {
    pub fn new(data_dir: &Path) -> io::Result<Snapshot> {
        let dir = data_dir.join("tmp");
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        loop {
            let mut raw = [0u8; 8];
            rand::fill(&mut raw[..]);
            let name: String = raw.iter().map(|b| format!("{b:02x}")).collect();
            let path = dir.join(format!(".backup-{name}.db"));
            // VACUUM INTO needs a path that does not exist.
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Snapshot(path)),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Writes the backup as a .tar.gz to `w`. Blocking; `snapshot` is the database copy the caller
/// took first.
pub fn create(snapshot: &Path, data_dir: &Path, version: &str, w: impl Write) -> io::Result<()> {
    let mut tar = tar::Builder::new(GzEncoder::new(w, Compression::default()));
    let manifest = Manifest { version: VERSION, created_at: GoTime(Utc::now()), dockfly: version.to_string() };
    let manifest = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    let mut header = regular_header(manifest.len() as u64, 0o644, Utc::now().timestamp().max(0) as u64);
    tar.append_data(&mut header, MANIFEST, &manifest[..])?;
    add_file(&mut tar, snapshot, Path::new("dockfly.db"))?;
    for f in FILES {
        match add_file(&mut tar, &data_dir.join(f), Path::new(f)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            r => r?,
        }
    }
    for d in DIRS {
        add_dir(&mut tar, data_dir, &data_dir.join(d))?;
    }
    tar.into_inner()?.finish()?;
    Ok(())
}

fn regular_header(size: u64, mode: u32, mtime: u64) -> Header {
    let mut h = Header::new_gnu();
    h.set_entry_type(EntryType::Regular);
    h.set_size(size);
    h.set_mode(mode);
    h.set_mtime(mtime);
    h
}

fn add_file<W: Write>(tar: &mut tar::Builder<W>, src: &Path, name: &Path) -> io::Result<()> {
    let file = File::open(src)?;
    let meta = file.metadata()?;
    let mut header = regular_header(meta.len(), meta.mode() & 0o777, meta.mtime().max(0) as u64);
    let mut data = file.take(meta.len());
    tar.append_data(&mut header, name, &mut data)?;
    if data.limit() != 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("{} shrank while it was copied", src.display())));
    }
    Ok(())
}

/// Adds the regular files under `dir`, in name order, skipping half-finished uploads.
fn add_dir<W: Write>(tar: &mut tar::Builder<W>, data_dir: &Path, dir: &Path) -> io::Result<()> {
    let mut entries = match fs::read_dir(dir) {
        Ok(rd) => rd.collect::<io::Result<Vec<_>>>()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if e.file_name().as_encoded_bytes().starts_with(b".staging-") {
            continue;
        }
        // Not followed: links are skipped, as Go's WalkDir.
        let (ty, path) = (e.file_type()?, e.path());
        if ty.is_dir() {
            add_dir(tar, data_dir, &path)?;
        } else if ty.is_file() {
            let name = path.strip_prefix(data_dir).expect("under the data folder");
            match add_file(tar, &path, name) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                r => r?,
            }
        }
    }
    Ok(())
}

/// Validates a backup and leaves it in `<data>/restore-pending`, without touching the data in
/// use: `apply_pending` applies it at the next start. Blocking.
pub fn stage(mut r: impl Read, data_dir: &Path) -> Result<Manifest, StageError> {
    let tmp = data_dir.join(STAGING);
    remove_all(&tmp)?;
    // Not recursive: it must be a new folder of ours.
    DirBuilder::new().mode(0o700).create(&tmp)?;
    let mut cleanup = RemoveOnDrop(Some(tmp.clone()));

    let mut magic = [0u8; 2];
    match r.read_exact(&mut magic) {
        Ok(()) if magic == [0x1f, 0x8b] => {}
        Ok(()) => return Err(invalid("not a .tar.gz")),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(invalid("not a .tar.gz")),
        // A wrong encryption password or a broken upload: say which.
        Err(e) => return Err(invalid(e)),
    }
    let allowance = Rc::new(Cell::new(MAX_TAR_HEAD));
    let input = Budget { inner: MultiGzDecoder::new(io::Cursor::new(magic).chain(r)), left: allowance.clone() };
    let mut archive = tar::Archive::new(input);
    let (mut manifest, mut has_db, mut total) = (None, false, 0u64);
    for entry in archive.entries().map_err(invalid)? {
        let mut entry = entry.map_err(invalid)?;
        // Until the next entry: this one's data, then at most the next headers.
        allowance.set(entry.size().div_ceil(512).saturating_mul(512).saturating_add(MAX_TAR_HEAD));
        if entry.header().entry_type() != EntryType::Regular {
            continue; // links and folders are never restored
        }
        let name = clean(&String::from_utf8_lossy(&entry.path_bytes()));
        if !allowed(&name) {
            continue; // only what a Dockfly backup may contain
        }
        let size = entry.size();
        total = total.saturating_add(size);
        if total > MAX_RESTORE_BYTES {
            return Err(invalid("too big"));
        }
        if name == MANIFEST {
            let mut raw = Vec::new();
            (&mut entry).take(1 << 20).read_to_end(&mut raw).map_err(|_| invalid("unreadable manifest"))?;
            // The first JSON value, as Go's decoder.
            let parsed = serde_json::Deserializer::from_slice(&raw).into_iter::<Manifest>().next();
            manifest = Some(parsed.and_then(Result::ok).ok_or_else(|| invalid("unreadable manifest"))?);
            continue;
        }
        has_db |= name == "dockfly.db";
        // `name` is clean and relative, and the staging folder holds no links: nothing leaves it.
        let dest = tmp.join(&name);
        if let Some(parent) = dest.parent() {
            DirBuilder::new().recursive(true).mode(0o755).create(parent)?;
        }
        let mode = (entry.header().mode().unwrap_or(0) & 0o777) | 0o600;
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&dest)?;
        io::copy(&mut (&mut entry).take(size), &mut f)?;
    }
    let manifest = match manifest {
        None => return Err(invalid(format!("not a Dockfly backup ({MANIFEST} is missing)"))),
        Some(m) if m.version > VERSION => {
            return Err(invalid(format!(
                "the backup comes from a newer version of Dockfly ({}); upgrade before restoring it",
                m.dockfly
            )));
        }
        Some(_) if !has_db => return Err(invalid("the database is missing")),
        Some(m) => m,
    };
    let pending = data_dir.join(PENDING);
    remove_all(&pending)?;
    fs::rename(&tmp, &pending)?;
    cleanup.0 = None;
    Ok(manifest)
}

/// What the tar reader may read between two entries beyond the previous entry's data: the
/// headers, a GNU long name or a PAX extension, which it holds whole in memory. Go caps PAX
/// records at 1 MiB.
const MAX_TAR_HEAD: u64 = (1 << 20) + 8 * 512;

/// Fails reads once `left` bytes were read: the tar crate has no cap of its own on the extension
/// entries it reads into memory.
struct Budget<R> {
    inner: R,
    left: Rc<Cell<u64>>,
}

impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.left.get();
        if left == 0 && !buf.is_empty() {
            return Err(io::Error::other("a tar header is too large"));
        }
        let max = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..max])?;
        self.left.set(left - n as u64);
        Ok(n)
    }
}

struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn remove_all(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Go's `strings.TrimPrefix(path.Clean("/"+name), "/")`: no `..` or root can remain.
fn clean(name: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in name.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

fn allowed(name: &str) -> bool {
    name == MANIFEST
        || name == "dockfly.db"
        || FILES.contains(&name)
        || DIRS.iter().any(|d| name.strip_prefix(d).is_some_and(|rest| rest.starts_with('/')))
}

/// Applies a backup left by `stage`; call it at startup, before opening the database. The
/// replaced data is kept in `<data>/before-restore-<date>`, which is returned.
///
/// It can be retried after an interruption: it reuses the same folder, does not set aside twice
/// what it already did (by then, the restored data) and moves the database last.
pub fn apply_pending(data_dir: &Path) -> io::Result<Option<PathBuf>> {
    let pending = data_dir.join(PENDING);
    match fs::metadata(&pending) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    let marker = pending.join(KEEP_MARKER);
    // An empty marker (a crash while writing it) counts as absent.
    let keep = match fs::read_to_string(&marker) {
        Ok(raw) if !raw.trim().is_empty() => data_dir.join(raw.trim()),
        _ => {
            let name = format!("before-restore-{}", Utc::now().format("%Y%m%d-%H%M%S"));
            let tmp = pending.join(".keep.tmp");
            OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?.write_all(name.as_bytes())?;
            fs::rename(&tmp, &marker)?;
            data_dir.join(name)
        }
    };
    DirBuilder::new().recursive(true).mode(0o700).create(keep.join("traefik"))?;
    // The database in use, with its WAL, and everything the backup replaces.
    let current = ["dockfly.db", "dockfly.db-wal", "dockfly.db-shm"].into_iter().chain(FILES).chain(DIRS);
    let done = pending.join(ASIDE_DONE);
    // After an interrupted run, `<data>` already holds restored entries that were absent before.
    if fs::symlink_metadata(&done).is_err() {
        for name in current {
            let (src, dst) = (data_dir.join(name), keep.join(name));
            if fs::symlink_metadata(&dst).is_ok() {
                continue; // set aside by an earlier attempt
            }
            if fs::symlink_metadata(&src).is_ok() {
                fs::rename(&src, &dst).map_err(|e| io::Error::new(e.kind(), format!("setting aside {name}: {e}")))?;
            }
        }
        File::create(&done)?;
    }
    for e in fs::read_dir(&pending)? {
        let e = e?;
        let name = e.file_name();
        // The database goes last: while it is still pending, a restart comes back here.
        if name == KEEP_MARKER || name == ASIDE_DONE || name == ".keep.tmp" || name == "dockfly.db" {
            continue;
        }
        let dst = data_dir.join(&name);
        if e.file_type()?.is_dir() {
            merge_dir(&e.path(), &dst)?; // traefik/ may exist already: move its contents
        } else {
            fs::rename(e.path(), dst)?;
        }
    }
    match fs::rename(pending.join("dockfly.db"), data_dir.join("dockfly.db")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::remove_dir_all(&pending)?;
    Ok(Some(keep))
}

fn merge_dir(src: &Path, dst: &Path) -> io::Result<()> {
    if fs::symlink_metadata(dst).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return fs::rename(src, dst);
    }
    for e in fs::read_dir(src)? {
        let e = e?;
        let (s, d) = (e.path(), dst.join(e.file_name()));
        if e.file_type()?.is_dir() {
            merge_dir(&s, &d)?;
        } else {
            fs::rename(s, d)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    /// A header with any name, even one the tar crate refuses to write (`..`, absolute).
    fn raw_header(name: &str, ty: EntryType, size: u64, link: &str) -> Header {
        let mut h = Header::new_old();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        h.set_entry_type(ty);
        h.set_size(size);
        h.set_mode(0o644);
        h.set_cksum();
        h
    }

    fn tar_gz(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (name, content) in entries {
            tar.append(&raw_header(name, EntryType::Regular, content.len() as u64, ""), content.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// Nothing staged or pending is left behind.
    fn assert_clean(dir: &Path) {
        for p in [STAGING, PENDING] {
            assert!(!dir.join(p).exists(), "{p} must not be left behind");
        }
    }

    const MANIFEST_V1: &str = r#"{"version":1}"#;

    #[allow(clippy::type_complexity)]
    #[test]
    fn stage_rejects_bad_archives() {
        let cases: [(&str, &[(&str, &str)], &str); 3] = [
            ("no manifest", &[("dockfly.db", "x")], "not a Dockfly backup (dockfly-backup.json is missing)"),
            ("no database", &[(MANIFEST, MANIFEST_V1)], "the database is missing"),
            (
                "future version",
                &[(MANIFEST, r#"{"version":99,"dockfly":"9.0"}"#), ("dockfly.db", "x")],
                "the backup comes from a newer version of Dockfly (9.0); upgrade before restoring it",
            ),
        ];
        for (case, entries, want) in cases {
            let dir = tempfile::tempdir().unwrap();
            match stage(&tar_gz(entries)[..], dir.path()) {
                Err(StageError::Invalid(d)) => assert_eq!(d, want, "{case}"),
                other => panic!("{case}: {other:?}"),
            }
            assert_clean(dir.path());
        }
        for garbage in [&b"not gzip"[..], &b""[..], &b"\x1f"[..]] {
            let dir = tempfile::tempdir().unwrap();
            match stage(garbage, dir.path()) {
                Err(e @ StageError::Invalid(_)) => assert_eq!(e.to_string(), "invalid backup: not a .tar.gz"),
                other => panic!("garbage: {other:?}"),
            }
            assert_clean(dir.path());
        }

        // Foreign files are ignored.
        let dir = tempfile::tempdir().unwrap();
        let archive = tar_gz(&[(MANIFEST, MANIFEST_V1), ("dockfly.db", "x"), ("other/file", "foreign"), ("builds/1.log", "no")]);
        let m = stage(&archive[..], dir.path()).unwrap();
        assert_eq!(m.version, 1);
        let pending = dir.path().join(PENDING);
        assert_eq!(read(&pending.join("dockfly.db")), "x");
        assert!(!pending.join("other").exists() && !pending.join("builds").exists());
        assert!(!pending.join(MANIFEST).exists(), "the manifest is read, not restored");
    }

    #[test]
    fn stage_never_writes_outside() {
        let outer = tempfile::tempdir().unwrap();
        let data = outer.path().join("data");
        fs::create_dir(&data).unwrap();
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let mut add = |name: &str, ty: EntryType, link: &str, content: &str| {
            tar.append(&raw_header(name, ty, content.len() as u64, link), content.as_bytes()).unwrap();
        };
        add(MANIFEST, EntryType::Regular, "", MANIFEST_V1);
        add("dockfly.db", EntryType::Regular, "", "db");
        add("../x", EntryType::Regular, "", "bad");
        add("/etc/x", EntryType::Regular, "", "bad");
        add("sites/../../x", EntryType::Regular, "", "bad");
        add("sites/l", EntryType::Symlink, "/", "");
        add("sites/l/x", EntryType::Regular, "", "inside");
        add("sites/h", EntryType::Link, "/etc/passwd", "");
        add("sites/../sites/ok", EntryType::Regular, "", "ok");
        add("/sites/abs", EntryType::Regular, "", "abs");
        let archive = tar.into_inner().unwrap().finish().unwrap();

        stage(&archive[..], &data).unwrap();
        let names = |p: &Path| fs::read_dir(p).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        assert_eq!(names(outer.path()), ["data"], "nothing next to the data folder");
        assert_eq!(names(&data), [PENDING], "nothing in the data folder but the pending backup");
        let pending = data.join(PENDING);
        let mut top = names(&pending);
        top.sort();
        assert_eq!(top, ["dockfly.db", "sites"]);
        // Names are cleaned into the folder; links are skipped, so `sites/l` is a real folder.
        let l = pending.join("sites/l");
        assert!(fs::symlink_metadata(&l).unwrap().file_type().is_dir());
        assert_eq!(read(&l.join("x")), "inside");
        assert!(fs::symlink_metadata(pending.join("sites/h")).is_err(), "hard links are skipped");
        assert_eq!(read(&pending.join("sites/ok")), "ok");
        assert_eq!(read(&pending.join("sites/abs")), "abs");
        assert!(!Path::new("/etc/x").exists());
    }

    #[test]
    fn tar_bomb_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        // Written by hand: a Builder would end the archive before the last header.
        let mut raw = Vec::new();
        for (name, content) in [(MANIFEST, MANIFEST_V1), ("sites/a", "a")] {
            raw.extend_from_slice(raw_header(name, EntryType::Regular, content.len() as u64, "").as_bytes());
            raw.extend_from_slice(content.as_bytes());
            raw.resize(raw.len().next_multiple_of(512), 0);
        }
        // The declared sizes add up to 10 GiB + 1. Only the header comes: the data must not be
        // waited for.
        let big = MAX_RESTORE_BYTES - MANIFEST_V1.len() as u64;
        raw.extend_from_slice(raw_header("sites/b", EntryType::Regular, big, "").as_bytes());
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&raw).unwrap();
        let archive = gz.finish().unwrap();

        match stage(&archive[..], dir.path()) {
            Err(StageError::Invalid(d)) => assert_eq!(d, "too big"),
            other => panic!("{other:?}"),
        }
        assert_clean(dir.path());
    }

    #[test]
    fn long_names_are_capped() {
        // Up to the cap, a long name works (the Builder writes a GNU long-name entry).
        let dir = tempfile::tempdir().unwrap();
        // Over the 100-byte ustar field, but each component within the OS's 255-byte limit.
        let long = format!("sites/{}/f", vec!["a".repeat(60); 5].join("/"));
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        for (name, content) in [(MANIFEST, MANIFEST_V1), ("dockfly.db", "db"), (long.as_str(), "long")] {
            let mut h = Header::new_gnu();
            h.set_entry_type(EntryType::Regular);
            h.set_size(content.len() as u64);
            h.set_mode(0o644);
            tar.append_data(&mut h, name, content.as_bytes()).unwrap();
        }
        let archive = tar.into_inner().unwrap().finish().unwrap();
        stage(&archive[..], dir.path()).unwrap();
        assert_eq!(read(&dir.path().join(PENDING).join(&long)), "long");

        // A 2 MiB long name is refused before it is held in memory.
        let dir = tempfile::tempdir().unwrap();
        let mut h = Header::new_gnu();
        h.set_path("@LongLink").unwrap();
        h.set_entry_type(EntryType::GNULongName);
        h.set_size(2 << 20);
        h.set_cksum();
        let mut raw = h.as_bytes().to_vec();
        raw.resize(raw.len() + (2 << 20), b'a');
        raw.extend_from_slice(raw_header("dockfly.db", EntryType::Regular, 0, "").as_bytes());
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&raw).unwrap();
        let archive = gz.finish().unwrap();
        assert!(matches!(stage(&archive[..], dir.path()), Err(StageError::Invalid(_))));
        assert_clean(dir.path());
    }

    #[test]
    fn clean_matches_go() {
        for (name, want) in [
            ("../../outside.txt", "outside.txt"),
            ("sites/../../../etc/x", "etc/x"),
            ("/abs/./x", "abs/x"),
            ("sites//1/", "sites/1"),
            ("..", ""),
        ] {
            assert_eq!(clean(name), want, "{name}");
        }
        assert!(allowed("sites/1/x") && allowed("acme-account.json") && allowed("traefik/acme.json"));
        assert!(!allowed("sites") && !allowed("sitesx/1") && !allowed(".keep") && !allowed("traefik/other"));
    }

    /// If the process dies halfway through applying the backup, the next start finishes the job
    /// without setting aside what was already restored and without overwriting the old data.
    #[test]
    fn apply_pending_resumes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(&dir.join("dockfly.db"), "old");
        write(&dir.join("secret.key"), "old");
        write(&dir.join(PENDING).join("dockfly.db"), "new");
        write(&dir.join(PENDING).join("secret.key"), "new");

        // The first attempt set the old data aside and moved secret.key, then died.
        let keep = "before-restore-1";
        write(&dir.join(PENDING).join(KEEP_MARKER), keep);
        fs::create_dir_all(dir.join(keep)).unwrap();
        fs::rename(dir.join("dockfly.db"), dir.join(keep).join("dockfly.db")).unwrap();
        fs::rename(dir.join("secret.key"), dir.join(keep).join("secret.key")).unwrap();
        fs::rename(dir.join(PENDING).join("secret.key"), dir.join("secret.key")).unwrap();

        let kept = apply_pending(dir).unwrap().expect("applied");
        assert_eq!(kept.file_name().unwrap(), keep);
        for (path, want) in [
            ("dockfly.db", "new"),
            ("secret.key", "new"),
            ("before-restore-1/dockfly.db", "old"),
            ("before-restore-1/secret.key", "old"),
        ] {
            assert_eq!(read(&dir.join(path)), want, "{path}");
        }
        assert!(!dir.join(PENDING).exists(), "the pending backup must disappear");
        assert!(apply_pending(dir).unwrap().is_none(), "a backup is applied once");
    }

    /// After the set-aside finished, a resumed run must not move the restored data aside again,
    /// and an empty marker counts as absent.
    #[test]
    fn apply_pending_resume_keeps_restored_data() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(&dir.join("dockfly.db"), "new");
        write(&dir.join("sites/1/f"), "restored");
        write(&dir.join(PENDING).join("dockfly.db"), "new");
        write(&dir.join(PENDING).join(KEEP_MARKER), "before-restore-2");
        write(&dir.join(PENDING).join(ASIDE_DONE), "");
        fs::create_dir_all(dir.join("before-restore-2")).unwrap();

        apply_pending(dir).unwrap().expect("applied");
        assert_eq!(read(&dir.join("sites/1/f")), "restored");
        assert!(!dir.join("before-restore-2/sites").exists());

        // An empty marker: the old data is still set aside, into a fresh folder.
        write(&dir.join("secret.key"), "old");
        write(&dir.join(PENDING).join("dockfly.db"), "newer");
        write(&dir.join(PENDING).join(KEEP_MARKER), "");
        let kept = apply_pending(dir).unwrap().expect("applied");
        assert_ne!(kept, dir);
        assert!(kept.starts_with(dir) && kept.file_name().unwrap().to_str().unwrap().starts_with("before-restore-"));
        assert_eq!(read(&kept.join("secret.key")), "old");
        assert_eq!(read(&dir.join("dockfly.db")), "newer");
    }
}
