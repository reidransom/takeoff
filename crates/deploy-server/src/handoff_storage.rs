//! Descriptor-relative sealing, installation and acknowledged handoff removal.
use super::*;
use std::os::unix::fs::PermissionsExt;
pub fn seal_tree(root: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    entries(root, |n| {
        match kind(root, n)? {
            Some(libc::S_IFDIR) => {
                seal_tree(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?
            }
            Some(libc::S_IFREG) => {
                let file = open_at(root, n, libc::O_RDONLY, 0)?;
                file.set_permissions(std::fs::Permissions::from_mode(0o440))?;
                file.sync_all()?;
            }
            _ => return Err(io::Error::other("unsafe handoff entry")),
        }
        Ok(())
    })?;
    root.set_permissions(std::fs::Permissions::from_mode(0o550))?;
    root.sync_all()
}
pub(super) fn writable_tree(root: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    root.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    entries(root, |n| {
        if kind(root, n)? == Some(libc::S_IFDIR) {
            writable_tree(&open_at(root, n, libc::O_RDONLY | libc::O_DIRECTORY, 0)?)?;
        }
        Ok(())
    })
}
pub fn remove_sealed_tree(parent: &File, path: &str) -> io::Result<()> {
    match open_directory(parent, path) {
        Ok(root) => writable_tree(&root)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return parent.sync_all(),
        Err(e) => return Err(e),
    }
    remove_tree(parent, path)
}

impl Candidate {
    pub fn publish_sealed(
        &mut self,
        candidates: &File,
        id: &str,
        deadline: tokio::time::Instant,
    ) -> io::Result<()> {
        seal_tree(&self.root)?;
        // Linux cross-parent directory rename must update '..'. Keep the root
        // owner-only until rename, then seal and sync before recording Held.
        self.root
            .set_permissions(std::fs::Permissions::from_mode(0o700))?;
        self.install_candidate(candidates, id, deadline)?;
        self.root
            .set_permissions(std::fs::Permissions::from_mode(0o550))?;
        self.root.sync_all()?;
        candidates.sync_all()
    }
    pub(super) fn install_candidate(
        &mut self,
        candidates: &File,
        id: &str,
        deadline: tokio::time::Instant,
    ) -> io::Result<()> {
        let id = name(id)?;
        if tokio::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "candidate deadline expired",
            ));
        }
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
}
