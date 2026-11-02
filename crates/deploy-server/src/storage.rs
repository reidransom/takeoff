//! All untrusted lookups remain relative to pinned directory descriptors.
use deploy_core::validate_relative_path;
use std::{
    ffi::{CStr, CString},
    fs::File,
    io,
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
};

fn name(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::other("NUL name"))
}
fn open_at(parent: &File, path: &CStr, flags: i32, mode: u32) -> io::Result<File> {
    // SAFETY: borrowed fd and C string are valid; successful fd has one owner.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            path.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            mode,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}
fn kind(parent: &File, path: &CStr) -> io::Result<Option<u32>> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    let result = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            path.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == 0 {
        Ok(Some(unsafe { stat.assume_init() }.st_mode & libc::S_IFMT))
    } else {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(e)
        }
    }
}
pub fn directory(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(path)?;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}
/// A transfer root has one service owner; recovery must never clean live work.
pub fn lock_transfer_root(root: &File) -> io::Result<()> {
    if unsafe { libc::flock(root.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
        return Err(io::Error::other("transfer root is already in use"));
    }
    entries(root, |entry| {
        if !matches!(entry.to_bytes(), b"blobs" | b"staging" | b"work")
            || kind(root, entry)? != Some(libc::S_IFDIR)
        {
            return Err(io::Error::other(
                "root contains an old mutable tree; use a fresh transfer root",
            ));
        }
        Ok(())
    })
}
pub fn open_directory(root: &File, path: &str) -> io::Result<File> {
    let (dir, leaf) = parent(root, path, false)?;
    open_at(&dir, &leaf, libc::O_RDONLY | libc::O_DIRECTORY, 0)
}
pub fn sync_tree(root: &File) -> io::Result<()> {
    entries(root, |n| {
        match kind(root, n)? {
            Some(libc::S_IFDIR) => {
                sync_tree(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?
            }
            Some(libc::S_IFREG) => open_at(root, n, libc::O_RDONLY, 0)?.sync_all()?,
            _ => return Err(io::Error::other("unsafe sync entry")),
        }
        Ok(())
    })?;
    root.sync_all()
}
pub fn subdirectory(root: &File, path: &str) -> io::Result<File> {
    validate_relative_path(path).map_err(io::Error::other)?;
    let mut current = root.try_clone()?;
    for part in path.split('/') {
        let n = name(part)?;
        if unsafe { libc::mkdirat(current.as_raw_fd(), n.as_ptr(), 0o750) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        current.sync_all()?;
        current = open_at(&current, &n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    }
    Ok(current)
}
fn parent(root: &File, path: &str, create: bool) -> io::Result<(File, CString)> {
    validate_relative_path(path).map_err(io::Error::other)?;
    let (prefix, leaf) = path.rsplit_once('/').unwrap_or(("", path));
    let mut dir = root.try_clone()?;
    if !prefix.is_empty() {
        if create {
            dir = subdirectory(root, prefix)?;
        } else {
            for part in prefix.split('/') {
                dir = open_at(&dir, &name(part)?, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
            }
        }
    }
    Ok((dir, name(leaf)?))
}
fn regular(parent: &File, leaf: &CStr) -> io::Result<()> {
    if let Some(k) = kind(parent, leaf)? {
        if k != libc::S_IFREG {
            return Err(io::Error::other("not a regular file"));
        }
    }
    Ok(())
}
pub fn read(root: &File, path: &str) -> io::Result<File> {
    let (dir, n) = parent(root, path, false)?;
    regular(&dir, &n)?;
    let file = open_at(&dir, &n, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not regular"));
    }
    Ok(file)
}
pub fn check(root: &File, path: &str) -> io::Result<()> {
    match parent(root, path, false) {
        Ok((dir, n)) => regular(&dir, &n),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
/// Anonymous inode on the destination filesystem; invisible to inventory walks.
pub struct Temporary {
    pub file: File,
}
impl Temporary {
    pub fn new(destination_root: &File) -> io::Result<Self> {
        Ok(Self {
            file: open_at(
                destination_root,
                c".",
                libc::O_RDWR | libc::O_TMPFILE,
                0o600,
            )?,
        })
    }
    pub fn install(self, root: &File, path: &str) -> io::Result<()> {
        let (dir, leaf) = parent(root, path, true)?;
        regular(&dir, &leaf)?;
        self.file.sync_all()?;
        let temporary = name(&uuid::Uuid::new_v4().to_string())?;
        // The source is our owned fd, not an untrusted path. Following this
        // procfs fd link is Linux's unprivileged O_TMPFILE linking mechanism.
        let source = name(&format!("/proc/self/fd/{}", self.file.as_raw_fd()))?;
        if unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                source.as_ptr(),
                dir.as_raw_fd(),
                temporary.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let result = unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                temporary.as_ptr(),
                dir.as_raw_fd(),
                leaf.as_ptr(),
            )
        };
        let error = if result < 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        // If rename failed, remove the only named link to the private inode.
        unsafe {
            libc::unlinkat(dir.as_raw_fd(), temporary.as_ptr(), 0);
        }
        match error {
            Some(error) => Err(error),
            None => dir.sync_all(),
        }
    }
}
pub fn remove(root: &File, path: &str) -> io::Result<()> {
    let (dir, n) = parent(root, path, false)?;
    regular(&dir, &n)?;
    if unsafe { libc::unlinkat(dir.as_raw_fd(), n.as_ptr(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
pub fn remove_directory(root: &File, path: &str) -> io::Result<()> {
    let (dir, n) = parent(root, path, false)?;
    if unsafe { libc::unlinkat(dir.as_raw_fd(), n.as_ptr(), libc::AT_REMOVEDIR) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
fn entries(dir: &File, mut visit: impl FnMut(&CStr) -> io::Result<()>) -> io::Result<()> {
    use std::os::fd::IntoRawFd;
    let raw = open_at(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)?.into_raw_fd();
    let stream = unsafe { libc::fdopendir(raw) };
    if stream.is_null() {
        unsafe {
            libc::close(raw);
        }
        return Err(io::Error::last_os_error());
    }
    struct Entries(*mut libc::DIR);
    impl Drop for Entries {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let stream = Entries(stream);
    loop {
        unsafe {
            *libc::__errno_location() = 0;
        }
        let item = unsafe { libc::readdir(stream.0) };
        if item.is_null() {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(0) {
                Ok(())
            } else {
                Err(e)
            };
        }
        let n = unsafe { CStr::from_ptr((*item).d_name.as_ptr()) };
        if n != c"." && n != c".." {
            visit(n)?;
        }
    }
}
pub fn inventory(root: &File) -> io::Result<Vec<String>> {
    fn visit(dir: &File, prefix: &str, out: &mut Vec<String>) -> io::Result<()> {
        entries(dir, |n| {
            let s = n.to_str().map_err(io::Error::other)?;
            let path = if prefix.is_empty() {
                s.to_owned()
            } else {
                format!("{prefix}/{s}")
            };
            match kind(dir, n)? {
                Some(libc::S_IFREG) => out.push(path),
                Some(libc::S_IFDIR) => visit(
                    &open_at(dir, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?,
                    &path,
                    out,
                )?,
                _ => return Err(io::Error::other("unsafe inventory entry")),
            }
            Ok(())
        })
    }
    let mut out = vec![];
    visit(root, "", &mut out)?;
    out.sort();
    Ok(out)
}

/// Enumerate pinned child directories, rejecting ambiguous candidate evidence.
pub fn directories(root: &File) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    entries(root, |n| {
        let _directory = open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        out.push(n.to_str().map_err(io::Error::other)?.to_owned());
        Ok(())
    })?;
    out.sort();
    Ok(out)
}

/// Only the exact two-level SHA-256 namespace is service-owned CAS content.
/// Unknown names are evidence, not deletion authority; links are never followed.
pub fn cas_digests(root: &File) -> io::Result<Vec<(String, u64)>> {
    let mut out = Vec::new();
    entries(root, |prefix| {
        let bytes = prefix.to_bytes();
        if bytes.len() != 2
            || !bytes
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return Ok(());
        }
        let directory = open_at(root, prefix, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        entries(&directory, |leaf| {
            let digest = leaf.to_str().map_err(io::Error::other)?;
            if deploy_core::validate_digest(digest).is_err()
                || !digest.as_bytes().starts_with(bytes)
            {
                return Ok(());
            }
            let file = read(&directory, digest)?;
            out.push((digest.to_owned(), file.metadata()?.len()));
            Ok(())
        })
    })?;
    out.sort();
    Ok(out)
}

/// Caller holds the collection write lock and has verified this digest's bytes.
pub fn remove_blob(root: &File, digest: &str) -> io::Result<()> {
    let path = blob_path(digest)?;
    let (dir, leaf) = parent(root, &path, false)?;
    regular(&dir, &leaf)?;
    if unsafe { libc::unlinkat(dir.as_raw_fd(), leaf.as_ptr(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    dir.sync_all()
}
/// Grant only the trusted admission group read access to this newly completed
/// candidate. Temporary/CAS inodes remain private; never repair existing trees.
fn share_and_sync_candidate(root: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    entries(root, |n| {
        match kind(root, n)? {
            Some(libc::S_IFDIR) => {
                share_and_sync_candidate(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?
            }
            Some(libc::S_IFREG) => {
                let file = open_at(root, n, libc::O_RDONLY, 0)?;
                file.set_permissions(std::fs::Permissions::from_mode(0o640))?;
                file.sync_all()?;
            }
            _ => return Err(io::Error::other("unsafe candidate sharing entry")),
        }
        Ok(())
    })?;
    root.set_permissions(std::fs::Permissions::from_mode(0o750))?;
    root.sync_all()
}
/// Private attempt directory. Drop removes only this attempt, never a candidate.
pub struct Candidate {
    pub root: File,
    parent: File,
    name: CString,
    installed: bool,
    pub reservation: Option<crate::plans::Reservation>,
}
impl Candidate {
    pub fn new(work: &File) -> io::Result<Self> {
        let n = name(&format!("candidate-{}", uuid::Uuid::new_v4()))?;
        if unsafe { libc::mkdirat(work.as_raw_fd(), n.as_ptr(), 0o700) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            root: open_at(work, &n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?,
            parent: work.try_clone()?,
            name: n,
            installed: false,
            reservation: None,
        })
    }
    pub fn publish(
        &mut self,
        candidates: &File,
        id: &str,
        deadline: tokio::time::Instant,
    ) -> io::Result<()> {
        let id = name(id)?;
        // Persist content inodes and nested directories before the envelope
        // becomes visible in staging; rename alone is not durability.
        share_and_sync_candidate(&self.root)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "candidate deadline expired",
            ));
        }
        // No replacement, even if a completed envelope already exists.
        if unsafe {
            libc::renameat2(
                self.parent.as_raw_fd(),
                self.name.as_ptr(),
                candidates.as_raw_fd(),
                id.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        self.installed = true;
        candidates.sync_all()?;
        self.parent.sync_all()
    }
    pub fn published(&self) -> bool {
        self.installed
    }
}
fn clear_directory(root: &File) -> io::Result<()> {
    entries(root, |n| {
        let flags = if kind(root, n)? == Some(libc::S_IFDIR) {
            clear_directory(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?;
            libc::AT_REMOVEDIR
        } else {
            0
        };
        if unsafe { libc::unlinkat(root.as_raw_fd(), n.as_ptr(), flags) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })
}
/// Only work/ is unreferenced after all process-local capabilities are lost.
/// Never sweep staging/: Dash may still need an unresolved publication candidate.
/// Walk pinned descriptors without following links, then persist the removals.
pub fn recover_work(work: &File) -> io::Result<()> {
    clear_directory(work)?;
    work.sync_all()
}
/// Remove only an explicitly owned tree; absence is already cleaned.
pub fn remove_tree(parent: &File, path: &str) -> io::Result<()> {
    let root = match open_directory(parent, path) {
        Ok(root) => root,
        // A previous attempt may have unlinked successfully but failed to sync
        // the parent. Confirm that durability before callers release quota.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return parent.sync_all(),
        Err(error) => return Err(error),
    };
    clear_directory(&root)?;
    remove_directory(parent, path)?;
    parent.sync_all()
}
/// Retained candidate payload bytes, including incomplete metadata. No manifest
/// is trusted as an accounting source and no CAS logical references are counted.
pub fn candidate_bytes(candidates: &File) -> io::Result<Vec<(String, u64)>> {
    fn bytes(root: &File) -> io::Result<u64> {
        let mut total = 0u64;
        entries(root, |n| {
            let size = match kind(root, n)? {
                Some(libc::S_IFDIR) => {
                    bytes(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?
                }
                Some(libc::S_IFREG) => open_at(root, n, libc::O_RDONLY, 0)?.metadata()?.len(),
                _ => return Err(io::Error::other("unsafe candidate accounting entry")),
            };
            total = total
                .checked_add(size)
                .ok_or_else(|| io::Error::other("candidate byte count overflow"))?;
            Ok(())
        })?;
        Ok(total)
    }
    let mut out = Vec::new();
    entries(candidates, |n| {
        let root = open_at(candidates, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        out.push((
            n.to_str().map_err(io::Error::other)?.to_owned(),
            bytes(&root)?,
        ));
        Ok(())
    })?;
    Ok(out)
}
impl Drop for Candidate {
    fn drop(&mut self) {
        if !self.installed {
            let cleanup = clear_directory(&self.root).and_then(|()| {
                if unsafe {
                    libc::unlinkat(
                        self.parent.as_raw_fd(),
                        self.name.as_ptr(),
                        libc::AT_REMOVEDIR,
                    )
                } < 0
                {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
            if let Err(e) = cleanup {
                eprintln!("candidate cleanup: {e}");
                if let Some(reservation) = self.reservation.take() {
                    reservation.preserve();
                }
            }
        }
    }
}
/// Return a verified, rewound blob. A corrupt existing entry is never a miss.
pub fn blob(root: &File, digest: &str, size: u64) -> io::Result<Option<File>> {
    use std::io::{Seek, SeekFrom};
    let path = blob_path(digest)?;
    let mut file = match read(root, &path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if deploy_core::hash_reader(&mut file)? != (size, digest.to_owned()) {
        return Err(io::Error::other("corrupt CAS blob"));
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(Some(file))
}
pub fn blob_path(digest: &str) -> io::Result<String> {
    deploy_core::validate_digest(digest).map_err(io::Error::other)?;
    Ok(format!("{}/{digest}", &digest[..2]))
}
/// Verify before creating the sole public link; linkat cannot replace a winner.
pub fn install_blob(mut temp: Temporary, root: &File, digest: &str, size: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let path = blob_path(digest)?;
    if size > deploy_core::MAX_SITE_FILE_BYTES {
        return Err(io::Error::other("oversized CAS blob"));
    }
    temp.file.seek(SeekFrom::Start(0))?;
    if deploy_core::hash_reader(&mut temp.file)? != (size, digest.to_owned()) {
        return Err(io::Error::other("invalid CAS content"));
    }
    temp.file.sync_all()?;
    let (dir, leaf) = parent(root, &path, true)?;
    let source = name(&format!("/proc/self/fd/{}", temp.file.as_raw_fd()))?;
    // SAFETY: all descriptors and names are live; linkat is atomic/no-replace.
    if unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            source.as_ptr(),
            dir.as_raw_fd(),
            leaf.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    } < 0
    {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
        if blob(root, digest, size)?.is_none() {
            return Err(io::Error::other("CAS winner disappeared"));
        }
    }
    dir.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    #[test]
    fn interrupted_blob_never_installs_and_corrupt_winner_is_not_repaired() {
        let d = tempfile::tempdir().unwrap();
        let root = directory(d.path()).unwrap();
        let (size, digest) = deploy_core::hash_reader(&b"complete"[..]).unwrap();
        {
            let mut interrupted = Temporary::new(&root).unwrap();
            interrupted.file.write_all(b"comp").unwrap();
        }
        assert!(blob(&root, &digest, size).unwrap().is_none());
        assert!(inventory(&root).unwrap().is_empty());
        subdirectory(&root, &digest[..2]).unwrap();
        let path = d.path().join(blob_path(&digest).unwrap());
        std::fs::write(&path, b"corrupt!").unwrap();
        let mut replacement = Temporary::new(&root).unwrap();
        replacement.file.write_all(b"complete").unwrap();
        assert!(install_blob(replacement, &root, &digest, size).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"corrupt!");
    }

    #[test]
    fn recovery_unlinks_work_without_following_external_or_namespace_links() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let root = directory(&d.path().join("root")).unwrap();
        let work = subdirectory(&root, "work").unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("precious"), b"retained").unwrap();
        std::fs::create_dir(d.path().join("root/work/attempt")).unwrap();
        std::fs::write(d.path().join("root/work/attempt/partial"), b"bad").unwrap();
        symlink(&outside, d.path().join("root/work/attempt/link")).unwrap();
        symlink(&outside, d.path().join("root/work/link")).unwrap();
        recover_work(&work).unwrap();
        recover_work(&work).unwrap();
        assert!(inventory(&work).unwrap().is_empty());
        assert_eq!(
            std::fs::read(outside.join("precious")).unwrap(),
            b"retained"
        );
        // The namespace itself must be a real directory, never an alias.
        std::fs::remove_dir(d.path().join("root/work")).unwrap();
        symlink(&outside, d.path().join("root/work")).unwrap();
        assert!(lock_transfer_root(&root).is_err());
        assert_eq!(
            std::fs::read(outside.join("precious")).unwrap(),
            b"retained"
        );
    }
    #[test]
    fn candidate_cleanup_and_no_replacement() {
        let d = tempfile::tempdir().unwrap();
        let work = directory(&d.path().join("work")).unwrap();
        let candidates = directory(&d.path().join("staging")).unwrap();
        let write = |candidate: &Candidate, bytes: &[u8]| {
            let mut t = Temporary::new(&candidate.root).unwrap();
            t.file.write_all(bytes).unwrap();
            t.install(&candidate.root, "public/nested/file").unwrap();
        };
        let mut expired = Candidate::new(&work).unwrap();
        write(&expired, b"expired");
        assert_eq!(
            expired
                .publish(&candidates, "expired", tokio::time::Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(!expired.published());
        drop(expired);
        assert!(open_directory(&candidates, "expired").is_err());
        let mut a = Candidate::new(&work).unwrap();
        write(&a, b"first");
        a.publish(
            &candidates,
            "id",
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        for (path, mode) in [
            ("id", 0o750),
            ("id/public", 0o750),
            ("id/public/nested", 0o750),
            ("id/public/nested/file", 0o640),
        ] {
            assert_eq!(
                std::fs::metadata(d.path().join("staging").join(path))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                mode,
            );
        }
        let mut b = Candidate::new(&work).unwrap();
        write(&b, b"second");
        assert!(b
            .publish(
                &candidates,
                "id",
                tokio::time::Instant::now() + std::time::Duration::from_secs(60)
            )
            .is_err());
        drop(b);
        assert_eq!(
            std::fs::read(d.path().join("staging/id/public/nested/file")).unwrap(),
            b"first"
        );
        assert_eq!(std::fs::read_dir(d.path().join("work")).unwrap().count(), 0);
        {
            let abandoned = Candidate::new(&work).unwrap();
            write(&abandoned, b"partial");
        }
        assert_eq!(std::fs::read_dir(d.path().join("work")).unwrap().count(), 0);
    }
    #[test]
    fn immutable_cas_and_racing_installs() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let root = directory(dir.path()).unwrap();
        let data = b"verified";
        let (size, digest) = deploy_core::hash_reader(&data[..]).unwrap();
        assert!(blob(&root, &digest, size).unwrap().is_none());
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut t = Temporary::new(&root).unwrap();
                    t.file.write_all(data).unwrap();
                    barrier.wait();
                    install_blob(t, &root, &digest, size).unwrap();
                });
            }
        });
        let inode = blob(&root, &digest, size)
            .unwrap()
            .unwrap()
            .metadata()
            .unwrap()
            .ino();
        let mut duplicate = Temporary::new(&root).unwrap();
        duplicate.file.write_all(data).unwrap();
        install_blob(duplicate, &root, &digest, size).unwrap();
        assert_eq!(
            blob(&root, &digest, size)
                .unwrap()
                .unwrap()
                .metadata()
                .unwrap()
                .ino(),
            inode
        );
        for bad in [&b"invalid!"[..], &b""[..], &b"verified-long"[..]] {
            let mut t = Temporary::new(&root).unwrap();
            t.file.write_all(bad).unwrap();
            assert!(install_blob(t, &root, &digest, size).is_err());
        }
        assert_eq!(
            deploy_core::hash_reader(blob(&root, &digest, size).unwrap().unwrap()).unwrap(),
            (size, digest.clone())
        );
        assert_eq!(inventory(&root).unwrap(), vec![blob_path(&digest).unwrap()]);
        std::fs::write(dir.path().join(blob_path(&digest).unwrap()), b"corrupt!").unwrap();
        assert!(blob(&root, &digest, size).is_err());
    }
    #[test]
    fn cas_boundaries_and_unsafe_entries() {
        for size in [0, deploy_core::MAX_SITE_FILE_BYTES as usize] {
            let dir = tempfile::tempdir().unwrap();
            let root = directory(dir.path()).unwrap();
            let bytes = vec![9; size];
            let (_, digest) = deploy_core::hash_reader(&bytes[..]).unwrap();
            let mut t = Temporary::new(&root).unwrap();
            t.file.write_all(&bytes).unwrap();
            install_blob(t, &root, &digest, size as u64).unwrap();
            assert_eq!(
                deploy_core::hash_reader(blob(&root, &digest, size as u64).unwrap().unwrap())
                    .unwrap(),
                (size as u64, digest)
            );
        }
        for unsafe_shard in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let root = directory(&dir.path().join("root")).unwrap();
            let (_, digest) = deploy_core::hash_reader(&b"x"[..]).unwrap();
            let shard = dir.path().join("root").join(&digest[..2]);
            let outside = dir.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            if unsafe_shard {
                std::os::unix::fs::symlink(&outside, shard).unwrap();
            } else {
                std::fs::create_dir(&shard).unwrap();
                std::os::unix::fs::symlink(&outside, shard.join(&digest)).unwrap();
            }
            assert!(blob(&root, &digest, 1).is_err());
            let mut t = Temporary::new(&root).unwrap();
            t.file.write_all(b"x").unwrap();
            assert!(install_blob(t, &root, &digest, 1).is_err());
            assert!(inventory(&directory(&outside).unwrap()).unwrap().is_empty());
        }
        let dir = tempfile::tempdir().unwrap();
        let root = directory(dir.path()).unwrap();
        let (_, digest) = deploy_core::hash_reader(&b"x"[..]).unwrap();
        subdirectory(&root, &digest[..2]).unwrap();
        let fifo = name(
            dir.path()
                .join(blob_path(&digest).unwrap())
                .to_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(blob(&root, &digest, 1).is_err());
    }
    #[test]
    fn replacement_and_confinement() {
        let base = tempfile::tempdir().unwrap();
        let root = directory(&base.path().join("root")).unwrap();
        let staging = directory(&base.path().join("staging")).unwrap();
        let mut t = Temporary::new(&staging).unwrap();
        t.file.write_all(b"old").unwrap();
        t.install(&root, "nested/file").unwrap();
        {
            let mut t = Temporary::new(&staging).unwrap();
            t.file.write_all(b"bad").unwrap();
        }
        let mut bytes = vec![];
        read(&root, "nested/file")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"old");
        let mut t = Temporary::new(&staging).unwrap();
        t.file.write_all(b"new").unwrap();
        t.install(&root, "nested/file").unwrap();
        assert_eq!(inventory(&root).unwrap(), vec!["nested/file"]);
        assert!(inventory(&staging).unwrap().is_empty());
        std::fs::write(base.path().join("outside"), b"sentinel").unwrap();
        std::os::unix::fs::symlink(base.path(), base.path().join("root/link")).unwrap();
        assert!(read(&root, "link/outside").is_err());
        assert!(Temporary::new(&staging)
            .unwrap()
            .install(&root, "link/outside")
            .is_err());
        std::os::unix::fs::symlink(base.path().join("outside"), base.path().join("root/leaf"))
            .unwrap();
        assert!(read(&root, "leaf").is_err());
        assert!(Temporary::new(&staging)
            .unwrap()
            .install(&root, "leaf")
            .is_err());
        let fifo = name(base.path().join("root/fifo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(read(&root, "fifo").is_err());
        assert!(Temporary::new(&staging)
            .unwrap()
            .install(&root, "fifo")
            .is_err());
        assert_eq!(
            std::fs::read(base.path().join("outside")).unwrap(),
            b"sentinel"
        );
        assert!(inventory(&root).is_err());
    }
}
