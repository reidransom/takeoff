//! Direct website build allocation and immutable filesystem identity.
use crate::{
    boundary_error::{Error, Result},
    storage,
    upload_sessions::valid_uuid,
};
use serde::{Deserialize, Serialize};
use std::{fs::File, io, os::unix::fs::MetadataExt};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildIdentity {
    pub device: u64,
    pub inode: u64,
}
impl BuildIdentity {
    pub fn capture(root: &File) -> io::Result<Self> {
        let metadata = root.metadata()?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    pub fn check(&self, root: &File) -> io::Result<()> {
        let actual = Self::capture(root)?;
        if self.device != actual.device || self.inode != actual.inode {
            return Err(io::Error::other("build identity changed"));
        }
        Ok(())
    }
}
fn builds(sites: &File, website: &str) -> io::Result<File> {
    deploy_core::validate_site(website).map_err(io::Error::other)?;
    let site = storage::subdirectory(sites, website)?;
    storage::subdirectory(&site, "builds")
}
pub fn allocate(sites: &File, website: &str, id: &str) -> Result<BuildIdentity> {
    if !valid_uuid(id) {
        return Err(Error::invalid());
    }
    let parent = builds(sites, website).map_err(Error::storage)?;
    let root = storage::exclusive_directory(&parent, id).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            Error::conflict("identity_conflict")
        } else {
            Error::storage(error)
        }
    })?;
    storage::subdirectory(&root, "public").map_err(Error::storage)?;
    BuildIdentity::capture(&root).map_err(Error::storage)
}
pub fn open(sites: &File, website: &str, id: &str, identity: BuildIdentity) -> io::Result<File> {
    deploy_core::validate_site(website).map_err(io::Error::other)?;
    if !valid_uuid(id) {
        return Err(io::Error::other("invalid build identity"));
    }
    let root = storage::open_directory(sites, &format!("{website}/builds/{id}"))?;
    identity.check(&root)?;
    Ok(root)
}
