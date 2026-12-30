//! The tars that go into containers, made from a repository's `.tar.gz` as GitHub and GitLab serve
//! it (Go's `repack`, `buildContext` and `projectArchive`). Pure `Read`/`Write` code: callers run it
//! in `spawn_blocking`.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use flate2::read::MultiGzDecoder;
use tar::{Archive, Builder, Entry, EntryType, Header};

/// The largest repository that goes into a container.
pub const MAX_CONTEXT_BYTES: u64 = 1 << 30;
/// The unprivileged user builds run as (`bun` in oven/bun, `node` in node).
pub const BUILD_UID: u64 = 1000;
/// Dockfly's Compose override, added to the project (a file by that name in the repo is dropped).
pub const OVERRIDE_FILE: &str = ".dockfly.override.yml";
/// The largest compose file read back for the relative-bind warnings.
const MAX_COMPOSE_BYTES: u64 = 1 << 20;

/// Turns the repository into the tar copied into a build container: drops the root folder
/// (`user-repo-sha/`), puts everything under `workspace/` and gives it to the build user, so that
/// the build can write (node_modules, dist…) without being root. Every folder is emitted, once,
/// before its contents: Docker would create the missing ones as root.
pub fn repack(gz: impl Read, w: impl Write, max: u64) -> io::Result<()> {
    let mut tw = Builder::new(w);
    let mut seen = HashSet::new();
    mkdir(&mut tw, &mut seen, b"workspace")?;
    let mut total = 0u64;
    walk(gz, true, |rest, entry| {
        total += entry.size();
        if total > max {
            return Err(io::Error::other(format!("the repository is larger than {} MiB", max >> 20)));
        }
        let name = [&b"workspace/"[..], &rest[..]].concat();
        let kind = entry.header().entry_type();
        if kind == EntryType::Directory {
            return mkdir(&mut tw, &mut seen, &name);
        }
        mkdir(&mut tw, &mut seen, parent(&name))?;
        let mut h = header(kind, entry.header().mode()? & 0o777, BUILD_UID);
        h.set_mtime(entry.header().mtime()?);
        let (size, target) = (entry.size(), target(entry));
        append(&mut tw, &mut h, &name, size, &target, entry)
    })?;
    tw.into_inner()?.flush()
}

/// Turns the repository into a build context: drops the root folder and, with `root_dir`, keeps
/// only that subfolder (monorepos), at the root.
pub fn build_context(gz: impl Read, w: impl Write, root_dir: &str) -> io::Result<()> {
    let prefix = clean(root_dir.as_bytes());
    let mut tw = Builder::new(w);
    let mut total = 0u64;
    walk(gz, false, |rest, entry| {
        let Some(name) = under(&rest, &prefix) else { return Ok(()) };
        total += entry.size();
        if total > MAX_CONTEXT_BYTES {
            return Err(too_large());
        }
        copy(&mut tw, name.to_vec(), entry, None)
    })?;
    tw.into_inner()?.flush()
}

/// Writes the project under `project/` for the Compose helper, without the repository's own
/// override file, and adds `override_yaml` as that file. Returns the compose file's contents
/// (`root_dir`-relative `compose_file`), empty when it is missing or 1 MiB or more.
pub fn project_archive(gz: impl Read, w: impl Write, root_dir: &str, compose_file: &str, override_yaml: &[u8]) -> io::Result<Vec<u8>> {
    let prefix = clean(root_dir.as_bytes());
    let mut tw = Builder::new(w);
    let mut h = header(EntryType::Directory, 0o755, 0);
    tw.append_data(&mut h, "project/", io::empty())?;
    let mut total = 0u64;
    let mut compose = Vec::new();
    walk(gz, false, |rest, entry| {
        let Some(name) = under(&rest, &prefix) else { return Ok(()) };
        if name == OVERRIDE_FILE.as_bytes() {
            return Ok(());
        }
        total += entry.size();
        if total > MAX_CONTEXT_BYTES {
            return Err(too_large());
        }
        let wanted = name == compose_file.as_bytes() && entry.header().entry_type() == EntryType::Regular;
        let name = [&b"project/"[..], name].concat();
        if wanted && entry.size() < MAX_COMPOSE_BYTES {
            compose.clear();
            entry.read_to_end(&mut compose)?;
            return copy(&mut tw, name, entry, Some(&compose[..]));
        }
        copy(&mut tw, name, entry, None)
    })?;
    let mut h = header(EntryType::Regular, 0o644, 0);
    h.set_size(override_yaml.len() as u64);
    tw.append_data(&mut h, format!("project/{OVERRIDE_FILE}"), override_yaml)?;
    tw.into_inner()?.flush()?;
    Ok(compose)
}

fn too_large() -> io::Error {
    io::Error::other(format!("the code is larger than {} MiB", MAX_CONTEXT_BYTES >> 20))
}

/// Calls `f` with every regular file, folder and symlink of a repository `.tar.gz`, named without
/// the root folder and cleaned as Go's `path.Clean` (no `..` is left). Hardlinks, devices and pax
/// globals are skipped, as are entries outside the root folder. With `prefix`, the archive's own
/// errors start with `reading the code: ` (Go does it only for `repack`).
fn walk<R: Read>(gz: R, prefix: bool, mut f: impl FnMut(Vec<u8>, &mut Entry<'_, MultiGzDecoder<R>>) -> io::Result<()>) -> io::Result<()> {
    let mut gz = MultiGzDecoder::new(gz);
    if gz.header().is_none()
        && let Err(e) = gz.read(&mut [0])
    {
        return Err(io::Error::new(e.kind(), format!("the downloaded code is not a .tar.gz: {e}")));
    }
    let reading = |e: io::Error| match prefix {
        true => io::Error::new(e.kind(), format!("reading the code: {e}")),
        false => e,
    };
    let mut archive = Archive::new(gz);
    for entry in archive.entries().map_err(reading)? {
        let mut entry = entry.map_err(reading)?;
        if !matches!(entry.header().entry_type(), EntryType::Regular | EntryType::Directory | EntryType::Symlink) {
            continue;
        }
        let rest = {
            let path = entry.path_bytes();
            match path.iter().position(|b| *b == b'/') {
                Some(slash) => clean(&path[slash + 1..]),
                None => continue,
            }
        };
        if !rest.is_empty() {
            f(rest, &mut entry)?;
        }
    }
    Ok(())
}

/// Go's `strings.TrimPrefix(path.Clean("/"+p), "/")`.
fn clean(p: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in p.split(|b| *b == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join(&b'/')
}

/// `name` below the folder `prefix` (cleaned; empty = the root), or `None` outside it.
fn under<'a>(name: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if prefix.is_empty() {
        return Some(name);
    }
    name.strip_prefix(prefix)?.strip_prefix(b"/").filter(|n| !n.is_empty())
}

fn parent(p: &[u8]) -> &[u8] {
    p.iter().rposition(|b| *b == b'/').map_or(&b""[..], |i| &p[..i])
}

fn path(name: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(name))
}

fn header(kind: EntryType, mode: u32, owner: u64) -> Header {
    let mut h = Header::new_gnu();
    h.set_entry_type(kind);
    h.set_mode(mode);
    h.set_uid(owner);
    h.set_gid(owner);
    h.set_size(0);
    h
}

/// Emits `dir` and the folders above it that were not emitted yet, parents first.
fn mkdir<W: Write>(tw: &mut Builder<W>, seen: &mut HashSet<Vec<u8>>, dir: &[u8]) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut d = dir;
    while !d.is_empty() && !seen.contains(d) {
        missing.push(d);
        d = parent(d);
    }
    for d in missing.into_iter().rev() {
        seen.insert(d.to_vec());
        let mut h = header(EntryType::Directory, 0o755, BUILD_UID);
        tw.append_data(&mut h, path(&[d, &b"/"[..]].concat()), io::empty())?;
    }
    Ok(())
}

/// Copies an entry under a new name, keeping its header (Go's `out := *hdr` without the pax
/// records). `data`, when given, is the entry's contents, already read.
fn copy<W: Write, R: Read>(tw: &mut Builder<W>, mut name: Vec<u8>, entry: &mut Entry<'_, R>, data: Option<&[u8]>) -> io::Result<()> {
    let old = entry.header();
    let kind = old.entry_type();
    // An empty numeric field reads as 0, as in Go's archive/tar.
    let mut h = header(kind, old.mode()?, old.uid().unwrap_or(0));
    h.set_gid(old.gid().unwrap_or(0));
    h.set_mtime(old.mtime().unwrap_or(0));
    if kind == EntryType::Directory {
        name.push(b'/');
    }
    match data {
        Some(data) => append(tw, &mut h, &name, data.len() as u64, b"", data),
        None => {
            let (size, target) = (entry.size(), target(entry));
            append(tw, &mut h, &name, size, &target, entry)
        }
    }
}

/// A symlink's target (empty for anything else).
fn target<R: Read>(entry: &Entry<'_, R>) -> Vec<u8> {
    entry.link_name_bytes().map(|l| l.into_owned()).unwrap_or_default()
}

/// Writes an entry with `h`'s type, mode, owner and time: a regular file of `size` bytes read from
/// `data`, a symlink to `target`, or an empty folder.
fn append<W: Write>(tw: &mut Builder<W>, h: &mut Header, name: &[u8], size: u64, target: &[u8], data: impl Read) -> io::Result<()> {
    match h.entry_type() {
        EntryType::Regular => {
            h.set_size(size);
            tw.append_data(h, path(name), data)
        }
        EntryType::Symlink if !target.is_empty() => tw.append_link(h, path(name), path(target)),
        _ => tw.append_data(h, path(name), io::empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a header with the name and link straight into it: the crate refuses hostile ones.
    fn raw(out: &mut Vec<u8>, name: &str, kind: EntryType, link: &str, size: u64, data: &[u8]) {
        let mut h = Header::new_gnu();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        h.set_entry_type(kind);
        h.set_size(size);
        h.set_mode(0o4755);
        h.set_uid(501);
        h.set_cksum();
        out.extend_from_slice(h.as_bytes());
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(512), 0);
    }

    fn file(out: &mut Vec<u8>, name: &str, data: &str) {
        raw(out, name, EntryType::Regular, "", data.len() as u64, data.as_bytes());
    }

    fn tgz(mut tar: Vec<u8>) -> Vec<u8> {
        tar.extend_from_slice(&[0; 1024]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    struct Out {
        name: String,
        kind: EntryType,
        owner: (u64, u64),
        mode: u32,
        link: String,
        data: Vec<u8>,
    }

    fn read(tar: &[u8]) -> Vec<Out> {
        let mut out = Vec::new();
        for e in Archive::new(tar).entries().unwrap() {
            let mut e = e.unwrap();
            let h = e.header().clone();
            let link = e.link_name_bytes().map(|l| String::from_utf8_lossy(&l).into_owned()).unwrap_or_default();
            let mut data = Vec::new();
            e.read_to_end(&mut data).unwrap();
            out.push(Out {
                name: String::from_utf8_lossy(&e.path_bytes()).into_owned(),
                kind: h.entry_type(),
                owner: (h.uid().unwrap(), h.gid().unwrap()),
                mode: h.mode().unwrap(),
                link,
                data,
            });
        }
        out
    }

    fn names(out: &[Out]) -> Vec<&str> {
        out.iter().map(|o| o.name.as_str()).collect()
    }

    #[test]
    fn build_context_keeps_only_the_root_dir() {
        let mut src = Vec::new();
        raw(&mut src, "repo-sha/apps/api/", EntryType::Directory, "", 0, b"");
        file(&mut src, "repo-sha/apps/api/Dockerfile", "FROM x");
        file(&mut src, "repo-sha/apps/api/main.go", "m");
        file(&mut src, "repo-sha/apps/web/x", "no");
        file(&mut src, "repo-sha/apps/apiary/x", "no");
        file(&mut src, "repo-sha/README", "no");
        let mut out = Vec::new();
        build_context(&tgz(src.clone())[..], &mut out, "/apps/api/").unwrap();
        let out = read(&out);
        assert_eq!(names(&out), ["Dockerfile", "main.go"]);
        assert_eq!(out[0].data, b"FROM x");
        // The header is kept as it was.
        assert_eq!((out[0].owner, out[0].mode), ((501, 0), 0o4755));

        let mut all = Vec::new();
        build_context(&tgz(src)[..], &mut all, "").unwrap();
        assert_eq!(
            names(&read(&all)),
            ["apps/api/", "apps/api/Dockerfile", "apps/api/main.go", "apps/web/x", "apps/apiary/x", "README"]
        );
    }

    #[test]
    fn repack_owns_and_orders() {
        let mut src = Vec::new();
        raw(&mut src, "pax_global_header", EntryType::XGlobalHeader, "", 0, b"");
        raw(&mut src, "repo-sha/", EntryType::Directory, "", 0, b"");
        file(&mut src, "repo-sha/src/a/b.txt", "hello");
        raw(&mut src, "repo-sha/src/", EntryType::Directory, "", 0, b"");
        raw(&mut src, "repo-sha/link", EntryType::Symlink, "src/a/b.txt", 0, b"");
        raw(&mut src, "repo-sha/hard", EntryType::Link, "repo-sha/src/a/b.txt", 0, b"");
        raw(&mut src, "repo-sha/dev", EntryType::Char, "", 0, b"");
        file(&mut src, "repo-sha/x/../../y.txt", "y");
        file(&mut src, "no-root", "no");
        let mut out = Vec::new();
        repack(&tgz(src)[..], &mut out, MAX_CONTEXT_BYTES).unwrap();
        let out = read(&out);
        assert_eq!(
            names(&out),
            ["workspace/", "workspace/src/", "workspace/src/a/", "workspace/src/a/b.txt", "workspace/link", "workspace/y.txt"]
        );
        assert!(out.iter().all(|o| o.owner == (BUILD_UID, BUILD_UID)));
        assert!(out.iter().filter(|o| o.kind == EntryType::Directory).all(|o| o.mode == 0o755));
        assert_eq!((out[3].mode, out[3].data.as_slice()), (0o755, &b"hello"[..]));
        assert_eq!((out[4].kind, out[4].link.as_str()), (EntryType::Symlink, "src/a/b.txt"));

        // The size is checked before reading: the header alone is enough.
        let mut big = Vec::new();
        raw(&mut big, "repo-sha/big", EntryType::Regular, "", MAX_CONTEXT_BYTES + 1, b"");
        let err = repack(&tgz(big)[..], &mut Vec::new(), MAX_CONTEXT_BYTES).unwrap_err();
        assert_eq!(err.to_string(), "the repository is larger than 1024 MiB");

        let err = repack(&b"not gzip"[..], &mut Vec::new(), MAX_CONTEXT_BYTES).unwrap_err();
        assert!(err.to_string().starts_with("the downloaded code is not a .tar.gz"), "{err}");
    }

    #[test]
    fn project_archive_skips_the_override() {
        let compose = "services:\n  web:\n    image: x\n";
        let mut src = Vec::new();
        file(&mut src, "repo-sha/stack/docker-compose.yml", compose);
        file(&mut src, "repo-sha/stack/.dockfly.override.yml", "services: {web: {privileged: true}}");
        file(&mut src, "repo-sha/stack/app.js", "js");
        file(&mut src, "repo-sha/other.txt", "no");
        let mut out = Vec::new();
        let got = project_archive(&tgz(src)[..], &mut out, "stack", "docker-compose.yml", b"{}").unwrap();
        assert_eq!(got, compose.as_bytes());
        let out = read(&out);
        assert_eq!(
            names(&out),
            ["project/", "project/docker-compose.yml", "project/app.js", "project/.dockfly.override.yml"]
        );
        assert_eq!(out[1].data, compose.as_bytes());
        assert_eq!((out[3].data.as_slice(), out[3].mode), (&b"{}"[..], 0o644));

        // A compose file of 1 MiB still goes in, but is not read back.
        let mut src = Vec::new();
        file(&mut src, "repo-sha/docker-compose.yml", &"#".repeat(1 << 20));
        let mut out = Vec::new();
        let got = project_archive(&tgz(src)[..], &mut out, "", "docker-compose.yml", b"{}").unwrap();
        assert!(got.is_empty());
        assert_eq!(read(&out)[1].data.len(), 1 << 20);
    }

    #[test]
    fn only_repack_says_reading_the_code() {
        let mut tar = Vec::new();
        file(&mut tar, "repo-sha/a.txt", "a");
        tar[0] ^= 1; // the checksum no longer matches
        let gz = tgz(tar);
        let err = repack(&gz[..], Vec::new(), 1 << 20).unwrap_err();
        assert!(err.to_string().starts_with("reading the code: "), "{err}");
        let err = build_context(&gz[..], Vec::new(), "").unwrap_err();
        assert!(!err.to_string().contains("reading the code"), "{err}");
    }
}
