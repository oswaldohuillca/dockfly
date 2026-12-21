//! Where database backups are stored: on disk for now (Go's `internal/objstore`, without S3, which
//! comes in phase 5).

use std::fmt;
use std::io;
use std::path::PathBuf;

use anyhow::bail;
use async_trait::async_trait;
use tokio::io::AsyncRead;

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
        let mut out = tokio::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp).await?;
        let copied = async {
            tokio::io::copy(&mut file, &mut out).await?;
            tokio::io::AsyncWriteExt::flush(&mut out).await?;
            out.sync_all().await
        }
        .await;
        drop(out);
        match copied {
            Ok(()) => tokio::fs::rename(&tmp, &path).await.inspect_err(|_| drop(std::fs::remove_file(&tmp)))?,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e.into());
            }
        }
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tokio::io::AsyncReadExt;

    use super::*;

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
