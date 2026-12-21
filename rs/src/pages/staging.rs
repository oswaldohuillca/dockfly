//! A deployment being written. Archives come from users and git hosts, so every name, size and
//! entry type in them is hostile.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use super::Limits;

/// `Invalid` is the uploaded content's fault (a 400); `Io` is the server's.
#[derive(Debug)]
pub enum StagingError {
    /// Go's text without the `invalid deployment: ` prefix.
    Invalid(String),
    Io(io::Error),
}

impl fmt::Display for StagingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StagingError::Invalid(m) => f.write_str(m),
            StagingError::Io(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for StagingError {}

impl From<io::Error> for StagingError {
    fn from(e: io::Error) -> Self {
        StagingError::Io(e)
    }
}

fn invalid<T>(message: impl Into<String>) -> Result<T, StagingError> {
    Err(StagingError::Invalid(message.into()))
}

/// Files go to a temporary folder that only `Storage::commit` publishes; dropping an
/// uncommitted `Staging` deletes it.
#[derive(Debug)]
pub struct Staging {
    pub(super) dir: PathBuf,
    /// Descriptor of `dir`: every write is resolved from it, never from a path.
    root: OwnedFd,
    limits: Limits,
    files: usize,
    bytes: u64,
}

/// A file being written into a `Staging`; its bytes count against the limits.
#[derive(Debug)]
pub struct StagedFile<'a> {
    staging: &'a mut Staging,
    file: File,
    rel: String,
}

impl StagedFile<'_> {
    pub fn write(&mut self, chunk: &[u8]) -> Result<(), StagingError> {
        if chunk.len() as u64 > self.remaining() {
            let max = self.staging.limits.max_bytes >> 20;
            return invalid(format!("the deployment is larger than {max} MiB uncompressed"));
        }
        self.file.write_all(chunk).map_err(|e| self.io_error(e))?;
        self.staging.bytes += chunk.len() as u64;
        Ok(())
    }

    fn remaining(&self) -> u64 {
        self.staging.limits.max_bytes - self.staging.bytes
    }

    fn io_error(&self, e: io::Error) -> io::Error {
        io::Error::new(e.kind(), format!("writing {}: {e}", self.rel))
    }
}

impl Staging {
    /// Takes over `dir`, which must exist.
    pub(super) fn open(dir: PathBuf, limits: Limits) -> io::Result<Staging> {
        let root = rustix::fs::open(&dir, DIR_FLAGS, Mode::empty())?;
        Ok(Staging { dir, root, limits, files: 0, bytes: 0 })
    }

    /// Writes a file; `name` is the path relative to the site, e.g. `assets/app.js`.
    pub fn add(&mut self, name: &str, r: &mut dyn Read) -> Result<(), StagingError> {
        self.add_raw(name.as_bytes(), r)
    }

    /// `None` for an ignored name, whose data the caller discards.
    pub fn create(&mut self, name: &str) -> Result<Option<StagedFile<'_>>, StagingError> {
        self.create_raw(name.as_bytes())
    }

    // Archives do not promise UTF-8 names; like Go, their bytes are kept as they are.
    fn add_raw(&mut self, name: &[u8], r: &mut dyn Read) -> Result<(), StagingError> {
        let Some(mut file) = self.create_raw(name)? else { return Ok(()) };
        // One byte more than allowed is enough to spot the excess of a zip bomb.
        let mut r = r.take(file.remaining().saturating_add(1));
        let mut buf = [0; 16 * 1024];
        loop {
            match r.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => file.write(&buf[..n])?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(file.io_error(e).into()),
            }
        }
    }

    fn create_raw(&mut self, name: &[u8]) -> Result<Option<StagedFile<'_>>, StagingError> {
        let Some(path) = clean_path(name) else { return Ok(None) };
        if self.files >= self.limits.max_files {
            return self.too_many_files();
        }
        let rel = String::from_utf8_lossy(&path).into_owned();
        let file = match create_beneath(&self.root, &path) {
            Ok(fd) => File::from(fd),
            Err(Errno::EXIST) => return invalid(format!("duplicate file: {rel}")),
            Err(e) => return invalid(format!("path {rel:?}: {}", io::Error::from(e))),
        };
        self.files += 1;
        Ok(Some(StagedFile { staging: self, file, rel }))
    }

    fn too_many_files<T>(&self) -> Result<T, StagingError> {
        invalid(format!("more than {} files", self.limits.max_files))
    }

    /// Extracts a whole .zip file.
    pub fn add_zip(&mut self, mut r: impl Read + Seek) -> Result<(), StagingError> {
        let archive_len = r.seek(SeekFrom::End(0))?;
        let source = RefCell::new(r);
        let budget = Cell::new(self.max_zip_index());
        let declared = Cell::new(0);
        let reader = ZipIndex {
            inner: Budgeted { inner: &source, budget: &budget },
            declared: &declared,
            max_entries: self.max_zip_index() / 46,
        };
        let Ok(mut zip) = zip::ZipArchive::new(reader) else {
            if budget.get() == 0 && declared.get() > self.limits.max_files as u64 {
                return self.too_many_files();
            }
            return invalid("not a valid .zip file");
        };
        budget.set(u64::MAX);
        // The crate stops at the declared count and leaves the reader there: one more header
        // means that the rest would be dropped in silence. With none declared it does not look for
        // the index, but a non-zero offset gives away that something lies before the end record.
        let mut next = [0; 4];
        let truncated = source.borrow_mut().read_exact(&mut next).is_err() || next == *b"PK\x01\x02";
        if truncated || (zip.is_empty() && zip.offset() != 0) {
            return invalid("not a valid .zip file");
        }
        // `ZipArchive` keeps only the last of several equal names.
        if zip.has_duplicate_names() {
            return invalid("duplicate file names in the .zip file");
        }

        // The index alone decides what gets extracted, before any entry is read.
        let mut wanted = Vec::new();
        let mut compressed: u64 = 0;
        for i in 0..zip.len() {
            let Ok(entry) = zip.by_index_data(i) else { continue };
            // Folders are created on write; symlinks and devices are discarded.
            let regular = entry.unix_mode().is_none_or(|m| matches!(m & 0o170000, 0 | 0o100000));
            if regular && !entry.is_dir() && clean_path(entry.name_raw()).is_some() {
                wanted.push(i);
                compressed = compressed.saturating_add(entry.compressed_size());
            }
        }
        if wanted.len() > self.limits.max_files - self.files {
            return self.too_many_files();
        }
        // Thousands of entries over the same data would cost hours of inflating.
        if compressed > archive_len {
            return invalid("not a valid .zip file");
        }

        for i in wanted {
            let name = zip.by_index_data(i).map(|e| e.name_raw().to_vec()).unwrap_or_default();
            match zip.by_index(i) {
                Ok(mut entry) => self.add_raw(&name, &mut entry)?,
                Err(e) => return invalid(format!("{}: {e}", String::from_utf8_lossy(&name))),
            }
        }
        Ok(())
    }

    /// Bytes that may be read to open a .zip. The crate keeps the whole index in memory, at up to
    /// some 17 times its size, so this also bounds the memory (about 180 MB by default).
    ///
    /// An entry takes 46 bytes, its name and some 36 bytes of timestamps: 512 bytes per allowed
    /// file cover one with a 90-byte path and its `__MACOSX` twin (353), with room for folders.
    /// The fixed part covers the search for the end record, behind a comment of up to 64 KiB.
    fn max_zip_index(&self) -> u64 {
        (256 << 10) + 512 * self.limits.max_files as u64
    }

    /// Extracts a tar. Drops the first component of every path (the tar's root folder) and, if
    /// `prefix` is not empty, only includes what is inside it. With the prefix `dist`:
    ///
    /// ```text
    /// web-abc123/dist/index.html  ->  index.html
    /// web-abc123/src/main.ts      ->  (ignored)
    /// ```
    pub fn add_tar(&mut self, r: impl Read, prefix: &str) -> Result<(), StagingError> {
        let bad_tar = |e: io::Error| StagingError::Invalid(format!("invalid tar: {e}"));
        let mut prefix = normalize(prefix.as_bytes());
        if !prefix.is_empty() {
            prefix.push(b'/');
        }
        let source = RefCell::new(r);
        let budget = Cell::new(0);
        let mut archive = tar::Archive::new(Budgeted { inner: &source, budget: &budget });
        let mut entries = archive.entries().map_err(bad_tar)?;
        loop {
            // The crate loads long names and pax records whole into memory, at their declared size.
            budget.set(MAX_TAR_HEADERS);
            let Some(entry) = entries.next() else { return Ok(()) };
            let mut entry = entry.map_err(bad_tar)?;
            budget.set(u64::MAX);

            let kind = entry.header().entry_type();
            // Its holes read as zeros up to a size the header makes up, so it cannot be skipped
            // by reading it. Git hosts never produce one.
            // A pax one is a regular file with a made-up name whose content starts with a map.
            if kind.is_gnu_sparse() || (kind.is_file() && is_pax_sparse(&mut entry).map_err(bad_tar)?) {
                return invalid("invalid tar: sparse files are not supported");
            }
            // Regular files only: no links, no devices. Old tars mark folders with a final slash.
            let path = entry.path_bytes().into_owned();
            if kind.is_file()
                && !path.ends_with(b"/")
                && let Some(name) = tar_name(&path, &prefix)
            {
                self.add_raw(name, &mut entry)?;
            }
            // Whatever is left is read here, so that the next header starts with a full budget.
            io::copy(&mut entry, &mut io::sink()).map_err(bad_tar)?;
        }
    }

    /// Validates the result and returns the file count and the total bytes. If everything ended
    /// up inside a single folder (e.g. a zip of `dist/`), moves it up one level so that
    /// `index.html` sits at the root.
    pub fn finish(&mut self) -> Result<(i64, i64), StagingError> {
        if self.files == 0 {
            return invalid("no file was received");
        }
        let mut entries = fs::read_dir(&self.dir)?;
        if let (Some(only), None) = (entries.next().transpose()?, entries.next())
            && only.file_type()?.is_dir()
            && only.file_name() != ".well-known"
        {
            self.hoist(&only.path())?;
        }
        Ok((self.files as i64, self.bytes as i64))
    }

    /// Moves the contents of `sub` into the staging folder. `sub` is first set aside outside it,
    /// so that no user file can collide with it.
    fn hoist(&self, sub: &Path) -> io::Result<()> {
        let tmp = self.hoist_dir();
        fs::rename(sub, &tmp)?;
        // Listed whole first, because the loop empties the folder.
        for entry in fs::read_dir(&tmp)?.collect::<io::Result<Vec<_>>>()? {
            fs::rename(entry.path(), self.dir.join(entry.file_name()))?;
        }
        fs::remove_dir(&tmp)
    }

    fn hoist_dir(&self) -> PathBuf {
        self.dir.with_added_extension("hoist")
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // After a commit neither exists any more.
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_dir_all(self.hoist_dir());
    }
}

const DIR_FLAGS: OFlags = OFlags::DIRECTORY.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// Creates `path` (cleaned) and its folders under `root`, without following any symlink.
fn create_beneath(root: &OwnedFd, path: &[u8]) -> rustix::io::Result<OwnedFd> {
    let mut parent = None;
    let mut segments = path.split(|b| *b == b'/').map(OsStr::from_bytes).peekable();
    while let Some(segment) = segments.next() {
        let dir = parent.as_ref().unwrap_or(root).as_fd();
        if segments.peek().is_none() {
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            return rustix::fs::openat(dir, segment, flags, Mode::from_raw_mode(0o644));
        }
        match rustix::fs::mkdirat(dir, segment, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e),
        }
        let next = rustix::fs::openat(dir, segment, DIR_FLAGS, Mode::empty())?;
        parent = Some(next);
    }
    Err(Errno::INVAL)
}

/// Bytes the headers of one tar entry may take: Go allows 1 MiB for each of the long name, the
/// long link and the pax records.
const MAX_TAR_HEADERS: u64 = 4 << 20;

fn is_pax_sparse(entry: &mut tar::Entry<impl Read>) -> io::Result<bool> {
    let Some(mut records) = entry.pax_extensions()? else { return Ok(false) };
    Ok(records.any(|r| r.is_ok_and(|r| r.key_bytes().starts_with(b"GNU.sparse."))))
}

/// Fails once `budget` bytes have been read.
struct Budgeted<'a, R> {
    inner: &'a RefCell<R>,
    budget: &'a Cell<u64>,
}

impl<R: Read> Read for Budgeted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let budget = self.budget.get();
        if budget == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "header too large"));
        }
        let max = usize::try_from(budget).unwrap_or(usize::MAX).min(buf.len());
        let n = self.inner.borrow_mut().read(&mut buf[..max])?;
        self.budget.set(budget - n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for Budgeted<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.borrow_mut().seek(pos)
    }
}

/// Refuses a .zip whose end record declares more than `max_entries`: the crate reserves memory for
/// the declared count before it reads any header, and only checks it against the archive's size.
///
/// The count is taken from the very record the crate is reading. Parsing the end record separately
/// (e.g. with the crate's `ZipIterable`) may settle on another one, because the two do not agree
/// on when to fall back to an earlier record.
struct ZipIndex<'a, R> {
    inner: Budgeted<'a, R>,
    /// The count in the last end record read.
    declared: &'a Cell<u64>,
    max_entries: u64,
}

impl<R: Read> Read for ZipIndex<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }

    // The crate reads the fixed part of every record with one call.
    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_exact(buf)?;
        let count = match (buf.len(), &*buf) {
            (22, [b'P', b'K', 5, 6, ..]) => &buf[10..12],
            (56, [b'P', b'K', 6, 6, ..]) => &buf[32..40],
            _ => return Ok(()),
        };
        let count = count.iter().rfold(0, |n, b| n << 8 | u64::from(*b));
        self.declared.set(count);
        if count > self.max_entries {
            // Nothing else can be read, so the crate cannot fall back to an earlier record.
            self.inner.budget.set(0);
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

impl<R: Seek> Seek for ZipIndex<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// The name of a tar entry inside the site; `None` if it is outside `prefix`, which is empty or
/// ends in a slash.
fn tar_name<'a>(path: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    let path = path.strip_prefix(b"./").unwrap_or(path);
    let root_end = path.iter().position(|b| *b == b'/')?;
    path[root_end + 1..].strip_prefix(prefix)
}

/// Resolves `.`, `..` and repeated slashes as if `path` hung from `/`, so that no `..` is left,
/// and returns it without the leading slash.
fn normalize(path: &[u8]) -> Vec<u8> {
    let mut segments = Vec::new();
    for segment in path.split(|b| *b == b'/') {
        match segment {
            b"" | b"." => {}
            b".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    segments.join(&b'/')
}

/// Turns an uploaded path into a safe relative one; `None` for files that must not be published.
fn clean_path(name: &[u8]) -> Option<Vec<u8>> {
    if name.contains(&0) {
        return None;
    }
    // Zips created on Windows use backslashes.
    let name: Vec<u8> = name.iter().map(|b| if *b == b'\\' { b'/' } else { *b }).collect();
    let rel = normalize(&name);
    if rel.is_empty() || rel.len() > 1024 || rel.iter().filter(|b| **b == b'/').count() > 64 {
        return None;
    }
    let ignored = |s: &[u8]| s.len() > 255 || [&b"__MACOSX"[..], b".DS_Store", b"Thumbs.db", b".git"].contains(&s);
    if rel.split(|b| *b == b'/').any(ignored) {
        return None;
    }
    Some(rel)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    use super::*;
    use crate::pages::{DEFAULT_LIMITS, Storage};

    /// The storage root is a subfolder, so that an escape has somewhere to land in `tmp`.
    fn staging(limits: Limits) -> (TempDir, Staging) {
        let tmp = tempfile::tempdir().unwrap();
        let staging = Storage::new(tmp.path().join("sites"), limits).new_staging(1).unwrap();
        (tmp, staging)
    }

    fn small(max_files: usize, max_bytes: u64) -> Limits {
        Limits { max_files, max_bytes }
    }

    fn make_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    /// Writes the name straight into the header: the crate refuses hostile ones.
    fn tar_entry(out: &mut Vec<u8>, name: &str, kind: tar::EntryType, link: &str, content: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(content.len() as u64);
        header.set_cksum();
        out.extend(header.as_bytes());
        out.extend(content);
        out.resize(out.len().next_multiple_of(512), 0);
    }

    fn make_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, content) in files {
            tar_entry(&mut out, name, tar::EntryType::Regular, "", content);
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    /// Everything under `dir`, as sorted relative paths; folders end in a slash.
    fn tree(dir: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let is_dir = path.symlink_metadata().unwrap().is_dir();
                let slash = if is_dir { "/" } else { "" };
                out.push(format!("{}{slash}", path.strip_prefix(root).unwrap().display()));
                if is_dir {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    #[track_caller]
    fn assert_nothing_outside(tmp: &TempDir, s: &Staging) {
        let staged = s.dir.strip_prefix(tmp.path()).unwrap().to_str().unwrap();
        let mut found = tree(tmp.path());
        found.retain(|p| !p.starts_with(&format!("{staged}/")));
        assert_eq!(found, ["sites/", "sites/1/"], "something was written outside");
    }

    #[track_caller]
    fn assert_invalid<T: fmt::Debug>(result: Result<T, StagingError>, message: &str) {
        match result {
            Err(StagingError::Invalid(m)) => assert_eq!(m, message),
            other => panic!("expected Invalid({message:?}), got {other:?}"),
        }
    }

    const HOSTILE: [&str; 5] = ["../evil", "/abs", "a/../../evil2", "..\\evil3", "C:\\x"];
    const CONTAINED: [&str; 6] = ["C:/", "C:/x", "abs", "evil", "evil2", "evil3"];

    #[test]
    fn zip_slip_stays_inside() {
        let files = HOSTILE.map(|n| (n, &b"bad"[..]));
        let (tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_zip(Cursor::new(make_zip(&files))).unwrap();
        assert_eq!(tree(&s.dir), CONTAINED);
        assert_nothing_outside(&tmp, &s);

        let names = HOSTILE.map(|n| format!("root/{n}"));
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), &b"bad"[..])).collect();
        let (tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_tar(&make_tar(&files)[..], "").unwrap();
        assert_eq!(tree(&s.dir), CONTAINED);
        assert_nothing_outside(&tmp, &s);
    }

    #[test]
    fn symlink_in_staging_cannot_escape() {
        let (tmp, mut s) = staging(DEFAULT_LIMITS);
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("target"), "untouched").unwrap();
        symlink(&outside, s.dir.join("dir")).unwrap();
        symlink(outside.join("target"), s.dir.join("file")).unwrap();
        symlink(outside.join("new"), s.dir.join("dangling")).unwrap();

        for name in ["dir/pwned", "dir/target", "dir/sub/pwned", "file", "dangling"] {
            let result = s.add(name, &mut &b"x"[..]);
            assert!(matches!(result, Err(StagingError::Invalid(_))), "{name}: {result:?}");
        }
        assert_eq!(tree(&outside), ["target"]);
        assert_eq!(fs::read_to_string(outside.join("target")).unwrap(), "untouched");
    }

    #[test]
    fn limits() {
        let (_tmp, mut s) = staging(small(2, 2 << 20));
        s.add("a", &mut &vec![0; 1 << 20][..]).unwrap();
        s.add("b", &mut &vec![0; 1 << 20][..]).unwrap();
        s.add(".git/ignored", &mut &b"x"[..]).unwrap();
        assert_invalid(s.add("c", &mut &b""[..]), "more than 2 files");
        assert_eq!(s.finish().unwrap(), (2, 2 << 20));

        let (_tmp, mut s) = staging(small(2, 2 << 20));
        let too_big = "the deployment is larger than 2 MiB uncompressed";
        assert_invalid(s.add("a", &mut io::repeat(0)), too_big);

        let (_tmp, mut s) = staging(small(2, 2 << 20));
        let mut file = s.create("a").unwrap().unwrap();
        file.write(&vec![0; 2 << 20]).unwrap();
        assert_invalid(file.write(b"x"), too_big);
    }

    #[test]
    fn zip_with_too_many_files_is_rejected_before_extracting() {
        let zip = |names: &[&str]| Cursor::new(make_zip(&names.iter().map(|n| (*n, &b"x"[..])).collect::<Vec<_>>()));
        let (_tmp, mut s) = staging(small(2, 100));
        assert_invalid(s.add_zip(zip(&["a", "b", "c"])), "more than 2 files");
        assert!(tree(&s.dir).is_empty());
        // Ignored files do not count.
        s.add_zip(zip(&["a", "b", "__MACOSX/a", "__MACOSX/b"])).unwrap();
        assert_eq!(tree(&s.dir), ["a", "b"]);
    }

    /// Overwrites the uncompressed size in the header with this signature.
    fn forge_size(zip: &mut [u8], signature: &[u8], offset: usize, size: u32) {
        let at = zip.windows(4).position(|w| w == signature).unwrap() + offset;
        zip[at..at + 4].copy_from_slice(&size.to_le_bytes());
    }

    #[test]
    fn zip_bomb_with_a_lying_size_is_cut() {
        let mut zip = make_zip(&[("bomb", &vec![0; 2 << 20])]);
        assert!(zip.len() < 10_000);
        forge_size(&mut zip, b"PK\x03\x04", 22, 10);
        let (_tmp, mut s) = staging(small(10, 1 << 20));
        let too_big = "the deployment is larger than 1 MiB uncompressed";
        assert_invalid(s.add_zip(Cursor::new(&zip)), too_big);
        assert!(fs::metadata(s.dir.join("bomb")).unwrap().len() <= 1 << 20);

        // With the index lying too, the crate stops at the declared size.
        forge_size(&mut zip, b"PK\x01\x02", 24, 10);
        let (_tmp, mut s) = staging(small(10, 1 << 20));
        s.add_zip(Cursor::new(&zip)).unwrap_err();
        assert!(fs::metadata(s.dir.join("bomb")).unwrap().len() <= 10);

        // What bounds the reads themselves.
        let mut source = io::repeat(0).take(2 << 20);
        let (_tmp, mut s) = staging(small(10, 1 << 20));
        assert_invalid(s.add("bomb", &mut source), too_big);
        assert_eq!((2 << 20) - source.limit(), (1 << 20) + 1);
    }

    #[test]
    fn overlapping_zip_entries_are_rejected() {
        let noise: Vec<u8> = (0..4096u32).flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()).collect();
        let mut zip = make_zip(&[("a", &noise), ("b", b"x")]);
        // The second index entry claims the first one's data size.
        let at = zip.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap() + 20;
        zip[at..at + 4].copy_from_slice(&(noise.len() as u32).to_le_bytes());
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        assert_invalid(s.add_zip(Cursor::new(zip)), "not a valid .zip file");
        assert!(tree(&s.dir).is_empty());
    }

    /// A zip whose index has one entry per name, all of them the same empty file.
    fn raw_zip(names: impl Iterator<Item = String>, declared: u16, extra: &[u8], comment: &[u8]) -> Vec<u8> {
        let mut zip = b"PK\x03\x04".to_vec();
        zip.resize(30, 0);
        for name in names {
            let mut header = [0; 46];
            header[..4].copy_from_slice(b"PK\x01\x02");
            header[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
            header[30..32].copy_from_slice(&(extra.len() as u16).to_le_bytes());
            zip.extend(header);
            zip.extend(name.as_bytes());
            zip.extend(extra);
        }
        let index_len = zip.len() as u32 - 30;
        zip.extend(b"PK\x05\x06\0\0\0\0");
        zip.extend(declared.to_le_bytes());
        zip.extend(declared.to_le_bytes());
        zip.extend(index_len.to_le_bytes());
        zip.extend(30u32.to_le_bytes());
        zip.extend((comment.len() as u16).to_le_bytes());
        zip.extend(comment);
        zip
    }

    fn numbered(n: usize) -> impl Iterator<Item = String> {
        (0..n).map(|i| format!("f{i}"))
    }

    #[test]
    fn oversized_zip_index_is_refused() {
        // Every 5-byte field costs the crate many times that in memory.
        let tiny_fields = b"\x99\x99\x01\0x".repeat(13_000);
        let (_tmp, mut s) = staging(small(10, 100));
        let zip = raw_zip(numbered(5), 5, &tiny_fields, b"");
        assert_invalid(s.add_zip(Cursor::new(zip)), "not a valid .zip file");

        let (_tmp, mut s) = staging(small(10, 100));
        let zip = raw_zip(numbered(11), 11, &tiny_fields, b"a comment");
        assert_invalid(s.add_zip(Cursor::new(zip)), "more than 10 files");
    }

    /// Reads as `zeros` zero bytes followed by `tail`, without holding the zeros in memory.
    struct ZerosThen {
        zeros: u64,
        tail: Vec<u8>,
        pos: u64,
    }

    impl Read for ZerosThen {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = if self.pos < self.zeros {
                io::repeat(0).take(self.zeros - self.pos).read(buf)?
            } else {
                (&self.tail[((self.pos - self.zeros) as usize).min(self.tail.len())..]).read(buf)?
            };
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Seek for ZerosThen {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            let len = self.zeros + self.tail.len() as u64;
            self.pos = match pos {
                SeekFrom::Start(n) => Some(n),
                SeekFrom::End(n) => len.checked_add_signed(n),
                SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            }
            .ok_or(io::ErrorKind::InvalidInput)?;
            Ok(self.pos)
        }
    }

    /// The three records that close a zip64 whose index starts at `index`; they start at `at`.
    fn zip64_end(entries: u64, index: u64, at: u64) -> Vec<u8> {
        let mut out = b"PK\x06\x06".to_vec();
        out.extend(44u64.to_le_bytes());
        out.extend([0; 12]);
        for n in [entries, entries, at - index, index] {
            out.extend(n.to_le_bytes());
        }
        out.extend(b"PK\x06\x07\0\0\0\0");
        out.extend(at.to_le_bytes());
        out.extend(1u32.to_le_bytes());
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend([0xff; 12]);
        out.extend([0; 2]);
        out
    }

    #[test]
    fn zip64_that_declares_millions_of_entries_is_refused() {
        // Enough room for that many headers, which is all the crate checks before reserving.
        const ENTRIES: u64 = 3_000_000;
        let zeros = ENTRIES * 47;
        // An empty zip ends right before: the crate must not fall back to it either.
        let mut tail = b"PK\x05\x06".to_vec();
        tail.resize(16, 0);
        tail.extend((zeros as u32).to_le_bytes());
        tail.extend([0; 2]);
        tail.extend(zip64_end(ENTRIES, ENTRIES, zeros + 22));
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        let result = s.add_zip(ZerosThen { zeros, tail, pos: 0 });
        assert_invalid(result, "more than 20000 files");

        // An honest zip64 still opens.
        let mut zip = raw_zip(numbered(10), 10, b"", b"");
        zip.truncate(zip.len() - 22);
        zip.extend(zip64_end(10, 30, zip.len() as u64));
        s.add_zip(Cursor::new(zip)).unwrap();
        assert_eq!(s.files, 10);
    }

    #[test]
    fn ordinary_zip_indexes_fit() {
        // As many files as allowed, each with the twin macOS adds, and the usual timestamps.
        let path = |i: usize| format!("site/assets/images/gallery/a-fairly-long-file-name-with-a-hash-0123456789abcdef-{i}.webp");
        let names = (0..20_000).flat_map(|i| [path(i), format!("__MACOSX/{}", path(i))]);
        let extra = [&b"\x99\x99\x20\0"[..], &[0; 32]].concat();
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_zip(Cursor::new(raw_zip(names, 40_000, &extra, b""))).unwrap();
        assert_eq!(s.files, 20_000);

        // Neither the data nor the search for the end record behind the longest comment counts.
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zip.start_file("big", stored).unwrap();
        zip.write_all(&vec![0; 2 << 20]).unwrap();
        zip.set_comment("c".repeat(u16::MAX.into())).unwrap();
        let (_tmp, mut s) = staging(small(1, 2 << 20));
        s.add_zip(zip.finish().unwrap()).unwrap();
        assert_eq!(s.finish().unwrap(), (1, 2 << 20));
    }

    #[test]
    fn zip_that_declares_too_few_entries_is_rejected() {
        for (entries, declared) in [(10, 4), (10, 0), (65_540, 4)] {
            let (_tmp, mut s) = staging(DEFAULT_LIMITS);
            let zip = raw_zip(numbered(entries), declared, b"", b"");
            assert_invalid(s.add_zip(Cursor::new(zip)), "not a valid .zip file");
            assert!(tree(&s.dir).is_empty());
        }
        // The same archive with an honest count, and an empty one.
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_zip(Cursor::new(raw_zip(numbered(10), 10, b"", b""))).unwrap();
        assert_eq!(s.files, 10);
        s.add_zip(Cursor::new(make_zip(&[]))).unwrap();
    }

    #[test]
    fn zip_drops_symlinks_and_rejects_garbage() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.add_symlink("link", "/etc/passwd", SimpleFileOptions::default()).unwrap();
        zip.add_directory("empty", SimpleFileOptions::default()).unwrap();
        zip.start_file("ok", SimpleFileOptions::default()).unwrap();
        let zip = zip.finish().unwrap();
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_zip(zip).unwrap();
        assert_eq!(tree(&s.dir), ["ok"]);
        assert_invalid(s.add_zip(Cursor::new(b"nope")), "not a valid .zip file");
    }

    #[test]
    fn add_tar_strips_the_root_and_the_prefix() {
        let mut src = Vec::new();
        tar_entry(&mut src, "web-abc/dist/link", tar::EntryType::Symlink, "/etc/passwd", b"");
        src.extend(make_tar(&[
            ("web-abc/dist/index.html", b"home"),
            ("./web-abc/dist/assets/a.js", b"js"),
            ("web-abc/distractor/x.html", b"no"),
            ("web-abc/src/main.ts", b"no"),
            ("web-abc/../../outside.txt", b"bad"),
            ("no-root", b"no"),
        ]));

        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_tar(&src[..], "/dist/").unwrap();
        assert_eq!(s.finish().unwrap(), (2, 6));
        assert_eq!(tree(&s.dir), ["assets/", "assets/a.js", "index.html"]);
        assert_eq!(fs::read_to_string(s.dir.join("index.html")).unwrap(), "home");

        // With no prefix, everything hanging off the root folder gets in.
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_tar(&src[..], "").unwrap();
        let all = [
            "dist/",
            "dist/assets/",
            "dist/assets/a.js",
            "dist/index.html",
            "distractor/",
            "distractor/x.html",
            "outside.txt",
            "src/",
            "src/main.ts",
        ];
        assert_eq!(tree(&s.dir), all);
    }

    #[test]
    fn tar_drops_links_and_devices() {
        use tar::EntryType::*;
        let mut src = Vec::new();
        for (name, kind) in
            [("r/sym", Symlink), ("r/hard", Link), ("r/fifo", Fifo), ("r/char", Char), ("r/block", Block)]
        {
            tar_entry(&mut src, name, kind, "/etc/passwd", b"");
        }
        src.extend(make_tar(&[("r/old-dir/", b""), ("r/a", b"1"), ("r/b", b"2")]));
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_tar(&src[..], "").unwrap();
        assert_eq!(tree(&s.dir), ["a", "b"]);
    }

    #[test]
    fn hostile_tar_headers_are_bounded() {
        // A long name of 64 MiB would be loaded whole.
        let mut src = Vec::new();
        tar_entry(&mut src, "x", tar::EntryType::GNULongName, "", &vec![b'a'; 64 << 20]);
        src.extend(make_tar(&[("r/a", b"1")]));
        let mut left = &src[..];
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        assert_invalid(s.add_tar(&mut left, ""), "invalid tar: header too large");
        assert_eq!((src.len() - left.len()) as u64, MAX_TAR_HEADERS);

        // Skipped content does not count as headers.
        let big = vec![0; MAX_TAR_HEADERS as usize + 1];
        let src = make_tar(&[("r/skipped/big", &big), ("r/dist/a", b"1")]);
        s.add_tar(&src[..], "dist").unwrap();
        assert_eq!(tree(&s.dir), ["a"]);

        // One empty block after an 8 GiB hole.
        let mut header = tar::Header::new_gnu();
        header.set_path("r/sparse").unwrap();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_size(0);
        let gnu = header.as_gnu_mut().unwrap();
        gnu.sparse[0].offset.copy_from_slice(b"77777777000\0");
        gnu.sparse[0].numbytes.copy_from_slice(b"00000000000\0");
        gnu.realsize.copy_from_slice(b"77777777000\0");
        header.set_cksum();
        let mut src = header.as_bytes().to_vec();
        src.resize(src.len() + 1024, 0);
        assert_invalid(s.add_tar(&src[..], ""), "invalid tar: sparse files are not supported");
    }

    #[test]
    fn pax_sparse_tar_files_are_rejected() {
        let mut src = Vec::new();
        let records = b"22 GNU.sparse.major=1\n22 GNU.sparse.minor=0\n";
        tar_entry(&mut src, "pax", tar::EntryType::XHeader, "", records);
        src.extend(make_tar(&[("r/GNUSparseFile.0/a", b"1")]));
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        assert_invalid(s.add_tar(&src[..], ""), "invalid tar: sparse files are not supported");
        assert!(tree(&s.dir).is_empty());
    }

    #[test]
    fn truncated_tar_is_rejected() {
        let src = make_tar(&[("r/a", &[1; 2000])]);
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        assert!(matches!(s.add_tar(&src[..1000], ""), Err(StagingError::Invalid(_))));
    }

    #[test]
    fn duplicate_names_are_rejected() {
        // The writer refuses equal names, so the second one is renamed afterwards.
        let mut zip = make_zip(&[("same", b"1"), ("samf", b"2")]);
        while let Some(at) = zip.windows(4).position(|w| w == b"samf") {
            zip[at + 3] = b'e';
        }
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        assert_invalid(s.add_zip(Cursor::new(zip)), "duplicate file names in the .zip file");

        // Different in the index, equal once cleaned.
        let zip = make_zip(&[("a.html", b"1"), ("./a.html", b"2")]);
        assert_invalid(s.add_zip(Cursor::new(zip)), "duplicate file: a.html");

        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        let src = make_tar(&[("r/a", b"1"), ("r/a", b"2")]);
        assert_invalid(s.add_tar(&src[..], ""), "duplicate file: a");
        assert_eq!(fs::read_to_string(s.dir.join("a")).unwrap(), "1");
    }

    #[test]
    fn ignored_names() {
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        let wide = format!("{0}/{0}/{0}/{0}/{1}", "w".repeat(250), "w".repeat(20));
        assert_eq!(wide.len(), 1024);
        let ignored = [
            ".git/x",
            "__MACOSX/x",
            "sub/.DS_Store",
            "Thumbs.db",
            "",
            "/",
            "a/..",
            "nul\0byte",
            &format!("{wide}w"),
            &format!("{}x", "a/".repeat(65)),
            &"s".repeat(256),
        ];
        for name in ignored {
            assert!(s.create(name).unwrap().is_none(), "{name:?} must be ignored");
        }
        assert_invalid(s.finish(), "no file was received");
        assert!(tree(&s.dir).is_empty());

        // Right at the limits.
        for name in [&wide, &format!("{}x", "a/".repeat(64)), &"s".repeat(255), ".gitignore", ".well-known/x"] {
            assert!(s.create(name).unwrap().is_some(), "{name:?} must be kept");
        }
    }

    #[test]
    fn names_that_are_not_utf8_keep_their_bytes() {
        let mut src = make_tar(&[("r/a?", b"1")]);
        src[3] = 0xf1;
        let sum: u32 = src[..148].iter().chain(&src[156..512]).map(|b| *b as u32).sum::<u32>() + 8 * 32;
        src[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        s.add_tar(&src[..], "").unwrap();
        assert!(s.dir.join(OsStr::from_bytes(b"a\xf1")).exists());
    }

    #[test]
    fn finish_hoists_a_single_folder() {
        let (_tmp, mut s) = staging(DEFAULT_LIMITS);
        // The inner `dist` must not collide with the folder being hoisted.
        let files = [("dist/index.html", &b"home"[..]), ("dist/dist/app.js", b"js")];
        s.add_zip(Cursor::new(make_zip(&files))).unwrap();
        assert_eq!(s.finish().unwrap(), (2, 6));
        assert_eq!(tree(&s.dir), ["dist/", "dist/app.js", "index.html"]);
        assert!(!s.hoist_dir().exists());

        for (name, expected) in [(".well-known/x", &[".well-known/", ".well-known/x"][..]), ("index.html", &["index.html"])]
        {
            let (_tmp, mut s) = staging(DEFAULT_LIMITS);
            s.add(name, &mut &b"x"[..]).unwrap();
            s.finish().unwrap();
            assert_eq!(tree(&s.dir), expected);
        }
    }

    #[test]
    fn drop_removes_the_folder() {
        let (tmp, mut s) = staging(DEFAULT_LIMITS);
        assert_eq!(fs::metadata(&s.dir).unwrap().permissions().mode() & 0o777, 0o700);
        s.add("a/b", &mut &b"x"[..]).unwrap();
        fs::create_dir(s.hoist_dir()).unwrap();
        drop(s);
        assert_eq!(fs::read_dir(tmp.path().join("sites/1")).unwrap().count(), 0);
    }

    #[test]
    fn commit_is_a_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = Storage::new(tmp.path().join("sites"), DEFAULT_LIMITS);
        let mut s = storage.new_staging(7).unwrap();
        s.add("assets/app.js", &mut &b"js"[..]).unwrap();
        let inode = fs::metadata(&s.dir).unwrap().ino();
        let staged = s.dir.clone();
        storage.commit(s, 7, 42).unwrap();

        let dir = storage.deployment_dir(7, 42);
        assert!(!staged.exists());
        assert_eq!(fs::metadata(&dir).unwrap().ino(), inode);
        for (path, mode) in [("", 0o700), ("assets", 0o755), ("assets/app.js", 0o644)] {
            assert_eq!(fs::metadata(dir.join(path)).unwrap().permissions().mode() & 0o777, mode, "{path}");
        }

        // A published deployment is never overwritten.
        let mut s = storage.new_staging(7).unwrap();
        s.add("other", &mut &b"x"[..]).unwrap();
        let staged = s.dir.clone();
        storage.commit(s, 7, 42).unwrap_err();
        assert!(!staged.exists());
        assert_eq!(tree(&dir), ["assets/", "assets/app.js"]);
    }
}
