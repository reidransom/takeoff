use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};

pub(super) enum OpenError {
    Unsafe,
    Io(io::Error),
}

impl From<io::Error> for OpenError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The caller must validate the wire path first. Every client-influenced lookup
/// stays relative to an open directory fd and never follows a symlink.
pub(super) fn open(root: &File, path: &str) -> Result<File, OpenError> {
    let mut components = path.split('/').peekable();
    let mut parent = None::<File>;
    while let Some(component) = components.next() {
        let name = CString::new(component).map_err(|_| OpenError::Unsafe)?;
        let directory = parent.as_ref().unwrap_or(root).as_raw_fd();
        if components.peek().is_none() {
            if let Some(stat) = stat_at(directory, &name)? {
                if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                    return Err(OpenError::Unsafe);
                }
            }
            return open_at(
                directory,
                &name,
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW,
                0o644,
            );
        }
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        parent = Some(match open_at(directory, &name, flags, 0) {
            Err(OpenError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                // SAFETY: directory is live and name is a NUL-terminated component.
                let result = unsafe { libc::mkdirat(directory, name.as_ptr(), 0o755) };
                if result == -1 {
                    let error = io::Error::last_os_error();
                    // Another request may have created this directory meanwhile.
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error.into());
                    }
                }
                open_at(directory, &name, flags, 0)?
            }
            result => result?,
        });
    }
    Err(OpenError::Unsafe)
}

fn stat_at(directory: RawFd, name: &CStr) -> Result<Option<libc::stat>, OpenError> {
    let mut stat = MaybeUninit::uninit();
    // SAFETY: directory is live, name is NUL-terminated, and stat is writable.
    let result = unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == 0 {
        // SAFETY: successful fstatat initialized stat.
        return Ok(Some(unsafe { stat.assume_init() }));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        Ok(None)
    } else {
        Err(error.into())
    }
}

fn open_at(
    directory: RawFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> Result<File, OpenError> {
    // SAFETY: directory is live and name is a NUL-terminated component. The
    // returned fd is owned here and immediately transferred to File on success.
    let fd = unsafe { libc::openat(directory, name.as_ptr(), flags | libc::O_CLOEXEC, mode) };
    if fd >= 0 {
        // SAFETY: fd is a new, valid, solely-owned descriptor.
        return Ok(unsafe { File::from_raw_fd(fd) });
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR) => Err(OpenError::Unsafe),
        _ => Err(error.into()),
    }
}
