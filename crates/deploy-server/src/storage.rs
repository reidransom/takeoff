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
pub fn subdirectory(root: &File, path: &str) -> io::Result<File> {
    validate_relative_path(path).map_err(io::Error::other)?;
    let mut current = root.try_clone()?;
    for part in path.split('/') {
        let n = name(part)?;
        if unsafe { libc::mkdirat(current.as_raw_fd(), n.as_ptr(), 0o700) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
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
            None => Ok(()),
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
pub fn inventory(root: &File) -> io::Result<Vec<String>> {
    fn visit(dir: &File, prefix: &str, out: &mut Vec<String>) -> io::Result<()> {
        // Open a fresh file description: dup would share the directory cursor.
        let fresh = open_at(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        use std::os::fd::IntoRawFd;
        let raw = fresh.into_raw_fd();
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
        let entries = Entries(stream);
        loop {
            unsafe {
                *libc::__errno_location() = 0;
            }
            let item = unsafe { libc::readdir(entries.0) };
            if item.is_null() {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(0) {
                    return Err(e);
                }
                break;
            }
            let n = unsafe { CStr::from_ptr((*item).d_name.as_ptr()) };
            let s = n.to_str().map_err(io::Error::other)?;
            if s == "." || s == ".." {
                continue;
            }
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
        }
        Ok(())
    }
    let mut out = vec![];
    visit(root, "", &mut out)?;
    out.sort();
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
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
