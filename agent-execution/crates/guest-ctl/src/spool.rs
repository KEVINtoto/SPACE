use std::{
    fs::File,
    io::{Read, Write},
    os::fd::OwnedFd,
    path::Path,
};

use agent_sandbox_protocol::guest::{
    BRIDGE_MAX_BYTES, BRIDGE_REQUEST_DIR, BRIDGE_RESPONSE_DIR, BridgeFile, BridgeFileKind,
    bridge_file_id,
};
use rustix::{
    fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat},
    io::Errno,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const ROOT: &str = "/run/agentui";
const REQUEST_DIR: &str = "req";
const RESPONSE_DIR: &str = "resp";
const TOKEN_NAME: &str = "guest.token";
const TOKEN_BYTES: usize = 64;
const ORPHAN_AGE_SECONDS: i64 = 10 * 60;
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("request file must use the guest bridge spool and a canonical UUIDv7 name")]
    InvalidRequestPath,
    #[error("guest bridge spool must be a private directory owned by the guest service user")]
    InsecureDirectory,
    #[error("guest bridge expected a regular file owned by the guest service user")]
    InsecureFile,
    #[error("guest token is missing or invalid")]
    InvalidToken,
    #[error("guest bridge file exceeds the byte limit")]
    TooLarge,
    #[error("guest bridge spool I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("guest bridge spool filesystem operation failed: {0}")]
    Filesystem(#[from] Errno),
}

pub struct Spool<'a> {
    root: &'a Path,
}

impl Spool<'static> {
    pub fn guest() -> Self {
        Self {
            root: Path::new(ROOT),
        }
    }
}

impl Spool<'_> {
    pub fn read_request(&self, path: &str, unlink: bool) -> Result<Vec<u8>, SpoolError> {
        let id =
            bridge_file_id(path, BridgeFileKind::Request).ok_or(SpoolError::InvalidRequestPath)?;
        let name = format!("req_{id}.json");
        let root = self.open_root()?;
        let directory = open_directory(&root, REQUEST_DIR)?;
        let file = open_regular_file(&directory, &name)?;
        if unlink {
            fs::unlinkat(&directory, name, AtFlags::empty())?;
        }
        read_bounded(file, BRIDGE_MAX_BYTES)
    }

    pub fn read_token(&self) -> Result<Vec<u8>, SpoolError> {
        let root = self.open_root()?;
        let file = open_regular_file(&root, TOKEN_NAME).map_err(|error| match error {
            SpoolError::Filesystem(Errno::NOENT) => SpoolError::InvalidToken,
            error => error,
        })?;
        let mut token = read_bounded(file, TOKEN_BYTES + 1)?;
        if token.last() == Some(&b'\n') {
            token.pop();
        }
        if token.len() != TOKEN_BYTES
            || !token
                .iter()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(SpoolError::InvalidToken);
        }
        Ok(token)
    }

    pub fn store_response(&self, bytes: &[u8]) -> Result<BridgeFile, SpoolError> {
        if bytes.len() > BRIDGE_MAX_BYTES {
            return Err(SpoolError::TooLarge);
        }
        let name = format!("resp_{}.json", Uuid::now_v7());
        let root = self.open_root()?;
        let directory = open_directory(&root, RESPONSE_DIR)?;
        let file = fs::openat(
            &directory,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )?;
        let mut file = File::from(file);
        if let Err(error) = file.write_all(bytes) {
            let _ = fs::unlinkat(&directory, &name, AtFlags::empty());
            return Err(error.into());
        }
        Ok(BridgeFile {
            response_file: format!("{BRIDGE_RESPONSE_DIR}/{name}"),
            sha256: hex::encode(Sha256::digest(bytes)),
            size_bytes: bytes.len(),
        })
    }

    fn open_root(&self) -> Result<OwnedFd, SpoolError> {
        let root = fs::open(self.root, DIRECTORY_FLAGS, Mode::empty())?;
        ensure_private_directory(&root)?;
        Ok(root)
    }

    fn prune(&self, now: i64) -> Result<(), SpoolError> {
        let root = self.open_root()?;
        prune_directory(
            &root,
            REQUEST_DIR,
            BRIDGE_REQUEST_DIR,
            BridgeFileKind::Request,
            now,
        )?;
        prune_directory(
            &root,
            RESPONSE_DIR,
            BRIDGE_RESPONSE_DIR,
            BridgeFileKind::Response,
            now,
        )
    }
}

/// Remove abandoned spool files without traversing links or touching the guest token.
pub fn prune_stale_spool() -> Result<(), SpoolError> {
    Spool::guest().prune(jiff::Timestamp::now().as_second())
}

fn prune_directory(
    root: &OwnedFd,
    name: &str,
    path: &str,
    kind: BridgeFileKind,
    now: i64,
) -> Result<(), SpoolError> {
    let directory = open_directory(root, name)?;
    let cutoff = now.saturating_sub(ORPHAN_AGE_SECONDS);
    for entry in Dir::read_from(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .to_str()
            .is_ok_and(|name| bridge_file_id(&format!("{path}/{name}"), kind).is_some())
        {
            continue;
        }
        let result = fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW);
        let Some(stat) = disappeared(result)? else {
            continue;
        };
        if is_regular_owned_file(&stat) && stat.st_mtime < cutoff {
            disappeared(fs::unlinkat(&directory, name, AtFlags::empty()))?;
        }
    }
    Ok(())
}

fn disappeared<T>(result: Result<T, Errno>) -> Result<Option<T>, Errno> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

fn open_directory(root: &OwnedFd, name: &str) -> Result<OwnedFd, SpoolError> {
    let directory = fs::openat(root, name, DIRECTORY_FLAGS, Mode::empty())?;
    ensure_private_directory(&directory)?;
    Ok(directory)
}

fn ensure_private_directory(directory: &OwnedFd) -> Result<(), SpoolError> {
    let stat = fs::fstat(directory)?;
    if stat.st_uid != rustix::process::geteuid().as_raw()
        || Mode::from_raw_mode(stat.st_mode).intersects(Mode::RWXG | Mode::RWXO)
    {
        return Err(SpoolError::InsecureDirectory);
    }
    Ok(())
}

fn open_regular_file(directory: &OwnedFd, name: &str) -> Result<File, SpoolError> {
    let file = fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?;
    if !is_regular_owned_file(&fs::fstat(&file)?) {
        return Err(SpoolError::InsecureFile);
    }
    Ok(File::from(file))
}

fn is_regular_owned_file(stat: &Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode).is_file()
        && stat.st_uid == rustix::process::geteuid().as_raw()
        && stat.st_nlink == 1
        && !Mode::from_raw_mode(stat.st_mode).intersects(Mode::WGRP | Mode::WOTH)
}

fn read_bounded(file: File, limit: usize) -> Result<Vec<u8>, SpoolError> {
    let mut content = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut content)?;
    if content.len() > limit {
        return Err(SpoolError::TooLarge);
    }
    Ok(content)
}

#[cfg(test)]
mod tests;
