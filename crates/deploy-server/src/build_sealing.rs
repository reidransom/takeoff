//! Durable sealing of the original completed build; no installation copy.
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
pub fn seal_tree(root: &File) -> io::Result<()> {
    entries(root, |n| {
        match kind(root, n)? {
            Some(libc::S_IFDIR) => {
                seal_tree(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?
            }
            Some(libc::S_IFREG) => {
                let file = open_at(root, n, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
                let metadata = file.metadata()?;
                if !metadata.is_file() || metadata.nlink() != 1 {
                    return Err(io::Error::other("multiply linked build file"));
                }
                if (metadata.mode() & 0o7777) != 0o440 {
                    file.set_permissions(std::fs::Permissions::from_mode(0o440))?;
                    file.sync_all()?;
                }
            }
            _ => return Err(io::Error::other("unsafe build entry")),
        }
        Ok(())
    })?;
    root.set_permissions(std::fs::Permissions::from_mode(0o550))?;
    root.sync_all()
}
#[cfg(test)]
pub fn writable_tree(root: &File) -> io::Result<()> {
    root.set_permissions(std::fs::Permissions::from_mode(0o750))?;
    entries(root, |n| {
        if kind(root, n)? == Some(libc::S_IFDIR) {
            writable_tree(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?;
        }
        Ok(())
    })
}
#[cfg(test)]
pub fn remove_sealed_tree(parent: &File, path: &str) -> io::Result<()> {
    match open_directory(parent, path) {
        Ok(root) => writable_tree(&root)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return parent.sync_all(),
        Err(e) => return Err(e),
    }
    remove_tree(parent, path)
}
