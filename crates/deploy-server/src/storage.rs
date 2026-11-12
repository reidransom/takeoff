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
#[path = "handoff_storage.rs"]
pub mod handoff;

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
        let owned = matches!(
            entry.to_str(),
            Ok("blobs" | "staging" | "work" | "sessions")
        );
        if !owned || kind(root, entry)? != Some(libc::S_IFDIR) {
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

/// Private attempt directory. Drop removes only this attempt, never a candidate.
pub struct Candidate {
    pub root: File,
    parent: File,
    name: CString,
    installed: bool,
    cleanup_attempted: bool,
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
            cleanup_attempted: false,
        })
    }
    /// Attempt exact work cleanup once, reporting failure to an owning caller.
    pub fn cleanup(&mut self) -> io::Result<()> {
        if self.installed || self.cleanup_attempted {
            return Ok(());
        }
        self.cleanup_attempted = true;
        handoff::writable_tree(&self.root)?;
        clear_directory(&self.root)?;
        if unsafe {
            libc::unlinkat(
                self.parent.as_raw_fd(),
                self.name.as_ptr(),
                libc::AT_REMOVEDIR,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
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
impl Drop for Candidate {
    fn drop(&mut self) {
        if let Err(e) = self.cleanup() {
            eprintln!("candidate cleanup: {e}");
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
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
        clear_directory(&work).unwrap();
        clear_directory(&work).unwrap();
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
                .publish_sealed(&candidates, "expired", tokio::time::Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(!expired.installed);
        drop(expired);
        assert!(open_directory(&candidates, "expired").is_err());
        let mut a = Candidate::new(&work).unwrap();
        write(&a, b"first");
        a.publish_sealed(
            &candidates,
            "id",
            tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        for (path, mode) in [
            ("id", 0o550),
            ("id/public", 0o550),
            ("id/public/nested", 0o550),
            ("id/public/nested/file", 0o440),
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
            .publish_sealed(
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
