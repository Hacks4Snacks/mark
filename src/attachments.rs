use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::FromRawFd;
use std::path::{Component, Path, PathBuf};

use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::config::{Config, home_dir};
use crate::persist::AttachmentInput;

pub const CAPTURE_VERSION: i64 = 2;

pub fn snapshot_root(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("attachments")
}

fn trusted_root(path: &Path, reject_broad: bool) -> Option<PathBuf> {
    let root = fs::canonicalize(path).ok()?;
    if !root.is_dir() || root.parent().is_none() {
        return None;
    }
    if reject_broad {
        let mut denied: Vec<PathBuf> = Vec::new();
        if let Ok(home) = fs::canonicalize(home_dir()) {
            let mut cur = Some(home.as_path());
            while let Some(p) = cur {
                denied.push(p.to_path_buf());
                cur = p.parent();
            }
        }
        for broad in [
            std::env::temp_dir(),
            PathBuf::from("/tmp"),
            PathBuf::from("/var"),
            PathBuf::from("/etc"),
            PathBuf::from("/usr"),
            PathBuf::from("/opt"),
            PathBuf::from("/System"),
            PathBuf::from("/System/Volumes"),
            PathBuf::from("/System/Volumes/Data"),
            PathBuf::from("/private"),
            PathBuf::from("/Volumes"),
            PathBuf::from("/Library"),
            PathBuf::from("/Applications"),
        ] {
            if let Ok(c) = fs::canonicalize(broad) {
                denied.push(c);
            }
        }
        let root_meta = fs::metadata(&root).ok()?;
        for d in denied {
            if root == d {
                return None;
            }
            if let Ok(dm) = fs::metadata(&d)
                && dm.dev() == root_meta.dev()
                && dm.ino() == root_meta.ino()
            {
                return None;
            }
        }
    }
    Some(root)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn relative_path(path: &Path, raw_root: &Path, canonical_root: &Path) -> Option<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        canonical_root.join(path)
    };
    let lexical = lexical_normalize(&joined);
    let raw_norm = lexical_normalize(raw_root);
    let rel = lexical
        .strip_prefix(canonical_root)
        .or_else(|_| lexical.strip_prefix(&raw_norm))
        .ok()?
        .to_path_buf();
    if rel.as_os_str().is_empty() {
        return None;
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return None,
        }
    }
    Some(rel)
}

/// Open a regular file beneath `root` without following any symlink along the path.
fn open_beneath(root: &Path, relative: &Path) -> Option<File> {
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let file_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    let root_c = CString::new(root.as_os_str().as_bytes()).ok()?;
    let mut dir_fd = unsafe { libc::open(root_c.as_ptr(), dir_flags) };
    if dir_fd < 0 {
        return None;
    }

    let parts: Vec<&std::ffi::OsStr> = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        unsafe { libc::close(dir_fd) };
        return None;
    }

    for part in &parts[..parts.len() - 1] {
        let Ok(cpart) = CString::new(part.as_bytes()) else {
            unsafe { libc::close(dir_fd) };
            return None;
        };
        let next_fd = unsafe { libc::openat(dir_fd, cpart.as_ptr(), dir_flags) };
        unsafe { libc::close(dir_fd) };
        if next_fd < 0 {
            return None;
        }
        dir_fd = next_fd;
    }

    let Ok(last_c) = CString::new(parts[parts.len() - 1].as_bytes()) else {
        unsafe { libc::close(dir_fd) };
        return None;
    };
    let fd = unsafe { libc::openat(dir_fd, last_c.as_ptr(), file_flags) };
    unsafe { libc::close(dir_fd) };
    if fd < 0 {
        return None;
    }

    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(file)
}

fn read_stable(mut file: File, cap: usize) -> Option<(Option<Vec<u8>>, usize)> {
    let before = file.metadata().ok()?;
    if !before.is_file() {
        return None;
    }
    let size = before.len() as usize;
    if size > cap {
        return Some((None, size));
    }
    let mut buf = Vec::with_capacity(size.min(cap));
    let mut handle = file.by_ref().take((cap + 1) as u64);
    handle.read_to_end(&mut buf).ok()?;
    let after = file.metadata().ok()?;
    if before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.len() != after.len()
        || before.mtime_nsec() != after.mtime_nsec()
        || buf.len() != after.len() as usize
    {
        return None;
    }
    if buf.len() > cap {
        return Some((None, buf.len()));
    }
    Some((Some(buf), size))
}

fn capture(
    path: &Path,
    raw_root: &Path,
    canonical_root: &Path,
    cap: usize,
) -> Option<(String, Option<Vec<u8>>, usize)> {
    let rel = relative_path(path, raw_root, canonical_root)?;
    let filename = rel.file_name()?.to_string_lossy().into_owned();
    let file = open_beneath(canonical_root, &rel)?;
    let (raw, size) = read_stable(file, cap)?;
    Some((filename, raw, size))
}

fn publish(cfg: &Config, raw: &[u8], session_id: &str) -> Option<(PathBuf, String)> {
    let session_key = &hex::encode(Sha256::digest(session_id.as_bytes()))[..24];
    let digest = hex::encode(Sha256::digest(raw));
    let root = snapshot_root(cfg);
    let directory = root.join(session_key);
    fs::create_dir_all(&directory).ok()?;
    let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
    let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
    let target = directory.join(&digest);
    if target.exists()
        && let Ok(existing) = fs::read(&target)
        && existing == raw
    {
        return Some((target, digest));
    }
    let tmp = tempfile::Builder::new()
        .prefix(".capture-")
        .tempfile_in(&directory)
        .ok()?;
    let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600));
    fs::write(tmp.path(), raw).ok()?;
    tmp.persist(&target).ok()?;
    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o600));
    Some((target, digest))
}

pub fn snapshot_file(
    cfg: &Config,
    path: &str,
    workspace: Option<&str>,
    session_id: &str,
) -> Option<AttachmentInput> {
    let ws = workspace?;
    let raw_root = Path::new(ws);
    let root = trusted_root(raw_root, true)?;
    let (filename, raw, size) =
        capture(Path::new(path), raw_root, &root, cfg.max_attachment_bytes)?;
    let mime = mime_guess::from_path(&filename)
        .first()
        .map(|m| m.to_string());
    match raw {
        None => Some(AttachmentInput {
            filename: Some(filename),
            source_path: None,
            stored_path: None,
            mime,
            size_bytes: Some(size as i64),
            content: None,
            storage_kind: Some("metadata".into()),
            sha256: None,
            capture_version: Some(CAPTURE_VERSION),
        }),
        Some(bytes) => {
            let (target, digest) = publish(cfg, &bytes, session_id)?;
            Some(AttachmentInput {
                filename: Some(filename),
                source_path: None,
                stored_path: Some(target.to_string_lossy().into_owned()),
                mime,
                size_bytes: Some(size as i64),
                content: None,
                storage_kind: Some("managed".into()),
                sha256: Some(digest),
                capture_version: Some(CAPTURE_VERSION),
            })
        }
    }
}

pub fn inline_file(cfg: &Config, path: &Path, root: &Path) -> Option<AttachmentInput> {
    let trusted = trusted_root(root, false)?;
    let (filename, raw, size) = capture(path, root, &trusted, cfg.max_attachment_bytes)?;
    let mime = mime_guess::from_path(&filename)
        .first()
        .map(|m| m.to_string());
    match raw {
        None => Some(AttachmentInput {
            filename: Some(filename),
            source_path: None,
            stored_path: None,
            mime,
            size_bytes: Some(size as i64),
            content: None,
            storage_kind: Some("metadata".into()),
            sha256: None,
            capture_version: Some(CAPTURE_VERSION),
        }),
        Some(bytes) => {
            let digest = hex::encode(Sha256::digest(&bytes));
            let content = String::from_utf8_lossy(&bytes).into_owned();
            Some(AttachmentInput {
                filename: Some(filename),
                source_path: None,
                stored_path: None,
                mime,
                size_bytes: Some(bytes.len() as i64),
                content: Some(content),
                storage_kind: Some("inline".into()),
                sha256: Some(digest),
                capture_version: Some(CAPTURE_VERSION),
            })
        }
    }
}

pub fn attachment_bytes(
    cfg: &Config,
    storage_kind: Option<&str>,
    stored_path: Option<&str>,
    content: Option<&str>,
    size_bytes: Option<i64>,
    sha256: Option<&str>,
    capture_version: Option<i64>,
) -> Option<Vec<u8>> {
    if !matches!(capture_version, Some(1) | Some(CAPTURE_VERSION)) {
        return None;
    }
    let digest = sha256?;
    let expected_size = usize::try_from(size_bytes?).ok()?;
    match storage_kind? {
        "inline" => {
            let raw = content?.as_bytes();
            if raw.len() != expected_size || raw.len() > cfg.max_attachment_bytes {
                return None;
            }
            if hex::encode(Sha256::digest(raw)) == digest {
                Some(raw.to_vec())
            } else {
                None
            }
        }
        "managed" => {
            let root = fs::canonicalize(snapshot_root(cfg)).ok()?;
            let candidate = fs::canonicalize(stored_path?).ok()?;
            let rel = candidate.strip_prefix(&root).ok()?;
            let file = open_beneath(&root, rel)?;
            let (raw_opt, actual_size) = read_stable(file, cfg.max_attachment_bytes)?;
            let raw = raw_opt?;
            if actual_size == expected_size && hex::encode(Sha256::digest(&raw)) == digest {
                Some(raw)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn attachment_text(
    cfg: &Config,
    storage_kind: Option<&str>,
    stored_path: Option<&str>,
    content: Option<&str>,
    size_bytes: Option<i64>,
    sha256: Option<&str>,
    capture_version: Option<i64>,
) -> Option<String> {
    let raw = attachment_bytes(
        cfg,
        storage_kind,
        stored_path,
        content,
        size_bytes,
        sha256,
        capture_version,
    )?;
    let check_len = raw.len().min(8192);
    if raw[..check_len].contains(&0) {
        return None;
    }
    String::from_utf8(raw).ok()
}

pub fn cleanup_unreferenced(conn: &Connection, cfg: &Config) {
    let mut referenced: HashSet<PathBuf> = HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT stored_path FROM documents WHERE stored_path IS NOT NULL \
         AND storage_kind IN ('managed', 'upload')",
    ) && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
    {
        for p in rows.flatten() {
            referenced.insert(PathBuf::from(p));
        }
    }
    let mut resolved: Option<HashSet<PathBuf>> = None;

    for dir in [snapshot_root(cfg), cfg.uploads_dir.clone()] {
        if !dir.is_dir() {
            continue;
        }
        for entry in walkdir::WalkDir::new(&dir)
            .min_depth(1)
            .into_iter()
            .flatten()
        {
            if !entry.file_type().is_file() || referenced.contains(entry.path()) {
                continue;
            }
            // Resolving every path is slow, so only do it once a literal match has failed.
            let resolved = resolved.get_or_insert_with(|| {
                referenced
                    .iter()
                    .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
                    .collect()
            });
            let p = fs::canonicalize(entry.path()).unwrap_or_else(|_| entry.path().to_path_buf());
            if !resolved.contains(&p) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}
