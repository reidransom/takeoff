//! All untrusted lookups remain relative to pinned directory descriptors.
use deploy_core::validate_relative_path;
use std::{
    ffi::{CStr, CString},
    fs::File,
    io,
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd},
    os::unix::fs::MetadataExt,
    path::Path,
};
#[path = "build_sealing.rs"]
pub mod sealing;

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
        let owned = matches!(entry.to_str(), Ok("sessions"));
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
pub fn exclusive_directory(root: &File, path: &str) -> io::Result<File> {
    let (parent, leaf) = parent(root, path, false)?;
    if unsafe { libc::mkdirat(parent.as_raw_fd(), leaf.as_ptr(), 0o750) } < 0 {
        return Err(io::Error::last_os_error());
    }
    parent.sync_all()?;
    open_at(&parent, &leaf, libc::O_RDONLY | libc::O_DIRECTORY, 0)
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
        } else {
            current.sync_all()?;
        }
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
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other("not a singly-linked regular file"));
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
    fn install_inner(self, root: &File, path: &str, mode: Option<u32>) -> io::Result<File> {
        use std::os::unix::fs::PermissionsExt;
        let (dir, leaf) = parent(root, path, true)?;
        regular(&dir, &leaf)?;
        if let Some(mode) = mode {
            self.file
                .set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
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
            None => Ok(dir),
        }
    }
    pub fn install(self, root: &File, path: &str) -> io::Result<()> {
        self.install_inner(root, path, None)?.sync_all()
    }
    pub fn install_build_file(self, root: &File, path: &str) -> io::Result<()> {
        self.install_inner(root, path, Some(0o440))?.sync_all()
    }
    pub fn install_build_file_unsynced(self, root: &File, path: &str) -> io::Result<File> {
        self.install_inner(root, path, Some(0o440))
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
    #[test]
    fn build_file_presealing_overwrite_cleanup_and_seal_tree() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let root = directory(&base.path().join("root")).unwrap();
        let build = subdirectory(&root, "build").unwrap();
        // Existing nested subdirectories succeed and reject non-directory collisions.
        let nested = subdirectory(&build, "public/assets/css").unwrap();
        let nested_again = subdirectory(&build, "public/assets/css").unwrap();
        assert_eq!(
            nested.metadata().unwrap().ino(),
            nested_again.metadata().unwrap().ino()
        );
        // Temporary::install preserves 0o600 (used for record.json).
        let mut rec = Temporary::new(&root).unwrap();
        rec.file.write_all(b"{}").unwrap();
        rec.install(&root, "record.json").unwrap();
        assert_eq!(
            std::fs::metadata(base.path().join("root/record.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        // Temporary::install_build_file installs at 0o440 and allows same-session overwrite.
        let mut f1 = Temporary::new(&build).unwrap();
        f1.file.write_all(b"v1").unwrap();
        f1.install_build_file(&build, "public/assets/css/app.css")
            .unwrap();
        let css_path = base.path().join("root/build/public/assets/css/app.css");
        assert_eq!(
            std::fs::metadata(&css_path).unwrap().permissions().mode() & 0o777,
            0o440
        );
        assert_eq!(
            std::fs::metadata(css_path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        let mut f2 = Temporary::new(&build).unwrap();
        f2.file.write_all(b"v2").unwrap();
        f2.install_build_file(&build, "public/assets/css/app.css")
            .unwrap();
        assert_eq!(std::fs::read(&css_path).unwrap(), b"v2");
        assert_eq!(
            std::fs::metadata(&css_path).unwrap().permissions().mode() & 0o777,
            0o440
        );
        // Non-directory collision in subdirectory() still fails.
        assert!(subdirectory(&build, "public/assets/css/app.css").is_err());

        // seal_tree rejects hardlinks, symlinks, and special files.
        let hardlink_outside = base.path().join("extra_link");
        std::fs::hard_link(&css_path, &hardlink_outside).unwrap();
        assert!(sealing::seal_tree(&build).is_err());
        std::fs::remove_file(&hardlink_outside).unwrap();

        let sym_path = base.path().join("root/build/public/sym");
        std::os::unix::fs::symlink(base.path().join("root/record.json"), &sym_path).unwrap();
        assert!(sealing::seal_tree(&build).is_err());
        std::fs::remove_file(&sym_path).unwrap();

        let fifo_path = base.path().join("root/build/public/fifo");
        let fifo_c = name(fifo_path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert!(sealing::seal_tree(&build).is_err());
        std::fs::remove_file(&fifo_path).unwrap();

        // Simulate a crash-recovered 0o600 file alongside an already-0o440 file.
        let mut legacy = Temporary::new(&build).unwrap();
        legacy.file.write_all(b"legacy").unwrap();
        legacy.install(&build, "public/legacy.txt").unwrap();
        let legacy_path = base.path().join("root/build/public/legacy.txt");
        assert_eq!(
            std::fs::metadata(&legacy_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        sealing::seal_tree(&build).unwrap();
        for file in [&css_path, &legacy_path] {
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o440
            );
        }
        for dir in [
            base.path().join("root/build"),
            base.path().join("root/build/public"),
            base.path().join("root/build/public/assets"),
            base.path().join("root/build/public/assets/css"),
        ] {
            assert_eq!(
                std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o550
            );
        }

        // Unsealed build tree containing 0o440 files removes cleanly via remove_tree.
        let temp_build = subdirectory(&root, "temp_build").unwrap();
        let mut f3 = Temporary::new(&temp_build).unwrap();
        f3.file.write_all(b"bye").unwrap();
        f3.install_build_file(&temp_build, "public/bye.txt")
            .unwrap();
        remove_tree(&root, "temp_build").unwrap();
        assert!(!base.path().join("root/temp_build").exists());
    }
}
