use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use agent_sandbox_protocol::policy::MAX_FILE_BYTES;
use agent_space_client::models::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use super::{DockerTarget, ExecutionError, ExecutionSandbox, guest_home, guest_path};

const MAX_LIST_ENTRIES: usize = 10_000;

pub(crate) enum FileAction {
    Stat(FileStatRequest),
    List(FileListRequest),
    Read(FileReadRequest),
    Write(FileWriteRequest),
    WriteBatch(FileWriteBatchRequest),
    Mkdir(FileMkdirRequest),
    Remove(FileRemoveRequest),
    Rename(FileRenameRequest),
}

impl FileAction {
    pub(crate) fn parse(action: &str, body: Value) -> Result<Self, serde_json::Error> {
        match action {
            "stat" => serde_json::from_value(body).map(Self::Stat),
            "list" => serde_json::from_value(body).map(Self::List),
            "read" => serde_json::from_value(body).map(Self::Read),
            "write" => serde_json::from_value(body).map(Self::Write),
            "write_batch" => serde_json::from_value(body).map(Self::WriteBatch),
            "mkdir" => serde_json::from_value(body).map(Self::Mkdir),
            "remove" => serde_json::from_value(body).map(Self::Remove),
            "rename" => serde_json::from_value(body).map(Self::Rename),
            _ => unreachable!("the router matches the native file actions"),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), agent_space_client::Error> {
        match self {
            Self::Read(request) => request.validate(),
            Self::Write(request) => request.validate(),
            Self::WriteBatch(request) => request.validate(),
            Self::List(request) if request.depth == Some(0) => Err(
                agent_space_client::Error::InvalidInput("file list depth must be positive"),
            ),
            _ => Ok(()),
        }
    }

    pub(crate) async fn execute(
        self,
        sandbox: ExecutionSandbox,
    ) -> Result<FileOutput, ExecutionError> {
        match sandbox {
            ExecutionSandbox::Local(dir) => {
                tokio::task::spawn_blocking(move || self.local(dir.path()))
                    .await
                    .map_err(io::Error::other)?
            }
            ExecutionSandbox::Docker(target) => self.docker(&target).await,
        }
    }

    fn local(self, root: &Path) -> Result<FileOutput, ExecutionError> {
        match self {
            Self::Stat(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                let file = local_path(root, &guest, true)?;
                FileOutput::json(FileStatResponse {
                    entry: info(&file, guest)?,
                })
            }
            Self::List(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                let file = local_path(root, &guest, false)?;
                let mut entries = Vec::new();
                list_directory(&file, &guest, req.depth.unwrap_or(1), &mut entries)?;
                entries.sort_by(|a, b| a.path.cmp(&b.path));
                FileOutput::json(FileListResponse { entries })
            }
            Self::Read(req) => {
                let file = local_path(root, &path(&req.path, req.user.as_deref())?, false)?;
                if !file.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "path is not a regular file",
                    )
                    .into());
                }
                let mut source = File::open(file)?;
                source.seek(SeekFrom::Start(req.offset))?;
                let mut output = Vec::new();
                source.take(req.length).read_to_end(&mut output)?;
                Ok(FileOutput::Bytes(output.into()))
            }
            Self::Write(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                let data = decode(&req.data_base64)?;
                write_file(root, &guest, &data, req.append, req.parents)?;
                FileOutput::json(FileWriteResponse {
                    bytes_written: data.len() as u64,
                })
            }
            Self::WriteBatch(req) => {
                let files_written = req.entries.len() as u64;
                let entries = req
                    .entries
                    .into_iter()
                    .map(|entry| {
                        Ok((
                            path(&entry.path, req.user.as_deref())?,
                            decode(&entry.data_base64)?,
                            entry.append,
                        ))
                    })
                    .collect::<Result<Vec<_>, ExecutionError>>()?;
                for (guest, data, append) in entries {
                    write_file(root, &guest, &data, append, req.parents)?;
                }
                FileOutput::json(FileWriteBatchResponse { files_written })
            }
            Self::Mkdir(req) => {
                let dir = local_path(root, &path(&req.path, req.user.as_deref())?, false)?;
                if req.parents {
                    fs::create_dir_all(dir)?;
                } else {
                    fs::create_dir(dir)?;
                }
                FileOutput::json(MutationResponse { ok: true })
            }
            Self::Remove(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                forbid_root(&guest)?;
                let file = local_path(root, &guest, true)?;
                let metadata = fs::symlink_metadata(&file)?;
                if metadata.is_dir() {
                    if req.recursive {
                        fs::remove_dir_all(file)?;
                    } else {
                        fs::remove_dir(file)?;
                    }
                } else {
                    fs::remove_file(file)?;
                }
                FileOutput::json(MutationResponse { ok: true })
            }
            Self::Rename(req) => {
                let old = path(&req.old_path, req.user.as_deref())?;
                let new = path(&req.new_path, req.user.as_deref())?;
                forbid_root(&old)?;
                forbid_root(&new)?;
                fs::rename(local_path(root, &old, true)?, local_path(root, &new, true)?)?;
                FileOutput::json(MutationResponse { ok: true })
            }
        }
    }

    async fn docker(self, target: &DockerTarget) -> Result<FileOutput, ExecutionError> {
        match self {
            Self::Stat(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                let data = docker_file(
                    target,
                    req.user.as_deref(),
                    &["find", &guest, "0", "0"],
                    &[],
                )
                .await?;
                let entry = docker_entries(&data)?
                    .pop()
                    .ok_or(ExecutionError::FileOperation)?;
                FileOutput::json(FileStatResponse { entry })
            }
            Self::List(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                let depth = req.depth.unwrap_or(1).to_string();
                let data = docker_file(
                    target,
                    req.user.as_deref(),
                    &["list", &guest, "1", &depth],
                    &[],
                )
                .await?;
                FileOutput::json(FileListResponse {
                    entries: docker_entries(&data)?,
                })
            }
            Self::Read(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                let data = docker_file(
                    target,
                    req.user.as_deref(),
                    &[
                        "read",
                        &guest,
                        &req.offset.to_string(),
                        &req.length.to_string(),
                    ],
                    &[],
                )
                .await?;
                Ok(FileOutput::Bytes(data.into()))
            }
            Self::Write(req) => {
                let user = req.user.as_deref();
                let guest = path(&req.path, user)?;
                let data = decode(&req.data_base64)?;
                docker_write(target, user, &guest, &data, req.append, req.parents).await?;
                FileOutput::json(FileWriteResponse {
                    bytes_written: data.len() as u64,
                })
            }
            Self::WriteBatch(req) => {
                let user = req.user.as_deref();
                let files_written = req.entries.len() as u64;
                let entries = req
                    .entries
                    .into_iter()
                    .map(|entry| {
                        Ok((
                            path(&entry.path, user)?,
                            decode(&entry.data_base64)?,
                            entry.append,
                        ))
                    })
                    .collect::<Result<Vec<_>, ExecutionError>>()?;
                for (guest, data, append) in entries {
                    docker_write(target, user, &guest, &data, append, req.parents).await?;
                }
                FileOutput::json(FileWriteBatchResponse { files_written })
            }
            Self::Mkdir(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                docker_file(
                    target,
                    req.user.as_deref(),
                    &["mkdir", &guest, flag(req.parents)],
                    &[],
                )
                .await?;
                FileOutput::json(MutationResponse { ok: true })
            }
            Self::Remove(req) => {
                let guest = path(&req.path, req.user.as_deref())?;
                forbid_root(&guest)?;
                docker_file(
                    target,
                    req.user.as_deref(),
                    &["remove", &guest, flag(req.recursive)],
                    &[],
                )
                .await?;
                FileOutput::json(MutationResponse { ok: true })
            }
            Self::Rename(req) => {
                let user = req.user.as_deref();
                let old = path(&req.old_path, user)?;
                let new = path(&req.new_path, user)?;
                forbid_root(&old)?;
                forbid_root(&new)?;
                docker_file(target, user, &["rename", &old, &new], &[]).await?;
                FileOutput::json(MutationResponse { ok: true })
            }
        }
    }
}

#[derive(Clone)]
pub(crate) enum FileOutput {
    Json(Value),
    Bytes(Bytes),
}

impl FileOutput {
    fn json(value: impl Serialize) -> Result<Self, ExecutionError> {
        Ok(Self::Json(
            serde_json::to_value(value).map_err(io::Error::other)?,
        ))
    }
}

fn path(raw: &str, user: Option<&str>) -> Result<String, ExecutionError> {
    guest_home(user)?;
    guest_path(raw, user)
}

fn forbid_root(path: &str) -> Result<(), ExecutionError> {
    if path == "/" {
        Err(ExecutionError::GuestPath)
    } else {
        Ok(())
    }
}

/// Resolve a simulated guest path within its temporary root.
pub(super) fn local_path(root: &Path, guest: &str, allow_final_link: bool) -> io::Result<PathBuf> {
    let mut current = root.to_owned();
    let mut parts = guest.trim_start_matches('/').split('/').peekable();
    while let Some(component) = parts.next() {
        current.push(component);
        if parts.peek().is_none() && allow_final_link {
            break;
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "guest path traverses a symbolic link",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(current)
}

fn decode(encoded: &str) -> Result<Vec<u8>, ExecutionError> {
    STANDARD
        .decode(encoded)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error).into())
}

fn write_file(
    root: &Path,
    guest: &str,
    data: &[u8],
    append: bool,
    parents: bool,
) -> io::Result<()> {
    let file = local_path(root, guest, false)?;
    let parent = file
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
    // The guest root belongs to the simulator and cannot become a file.
    if guest == "/" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot replace the guest root",
        ));
    }
    if parents {
        fs::create_dir_all(parent)?;
    }
    if append {
        return OpenOptions::new()
            .create(true)
            .append(true)
            .open(file)?
            .write_all(data);
    }
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    if let Ok(meta) = fs::metadata(&file) {
        temporary.as_file().set_permissions(meta.permissions())?;
    }
    temporary.write_all(data)?;
    temporary.persist(file)?;
    Ok(())
}

fn list_directory(
    path: &Path,
    guest: &str,
    depth: u32,
    entries: &mut Vec<FileInfo>,
) -> io::Result<()> {
    let mut directories = vec![(path.to_owned(), guest.to_owned(), depth)];
    while let Some((path, guest, depth)) = directories.pop() {
        for entry in fs::read_dir(path)? {
            if entries.len() == MAX_LIST_ENTRIES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "too many file list entries",
                ));
            }
            let entry = entry?;
            let path = entry.path();
            let guest = format!(
                "{}/{}",
                guest.trim_end_matches('/'),
                entry.file_name().to_string_lossy()
            );
            let item = info(&path, guest.clone())?;
            if depth > 1 && item.file_type == FileType::Directory {
                directories.push((path, guest, depth - 1));
            }
            entries.push(item);
        }
    }
    Ok(())
}

fn info(file: &Path, guest: String) -> io::Result<FileInfo> {
    let meta = fs::symlink_metadata(file)?;
    let file_type = if meta.is_file() {
        FileType::File
    } else if meta.is_dir() {
        FileType::Directory
    } else if meta.is_symlink() {
        FileType::Symlink
    } else {
        FileType::Other
    };
    let symlink_target = if meta.is_symlink() {
        Some(fs::read_link(file)?.to_string_lossy().into_owned())
    } else {
        None
    };
    Ok(FileInfo {
        name: guest
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("/")
            .to_owned(),
        path: guest,
        file_type,
        size_bytes: meta.len(),
        mode: meta.mode() & 0o7777,
        modified_at: Timestamp::from_second(meta.mtime())
            .ok()
            .map(|time| time.to_string()),
        owner_uid: meta.uid(),
        owner_gid: meta.gid(),
        symlink_target,
        link_count: Some(meta.nlink()),
    })
}

const DOCKER_FILES: &str = r#"
op=$1
p=$2
case "$op" in
    find|list)
        [ -e "$p" ] || [ -L "$p" ] || exit 44
        if [ "$op" = list ]; then [ -d "$p" ] || exit 48; fi
        exec find -P "$p" -mindepth "$3" -maxdepth "$4" -printf '%m\0%s\0%T@\0%U\0%G\0%n\0%y\0%p\0%l\0'
        ;;
    read)
        [ -f "$p" ] || exit 44
        exec dd if="$p" iflag=skip_bytes,count_bytes skip="$3" count="$4" status=none
        ;;
    write)
        parent=${p%/*}
        [ -n "$parent" ] || parent=/
        if [ "$4" = 1 ]; then mkdir -p -- "$parent" || exit 48; fi
        [ -d "$parent" ] || exit 44
        [ ! -L "$p" ] && [ ! -d "$p" ] || exit 48
        if [ "$3" = 1 ]; then exec cat >> "$p"; fi
        tmp=$(mktemp -- "$parent/.mock-space-XXXXXXXX") || exit 48
        trap 'rm -f -- "$tmp"' EXIT
        cat > "$tmp" || exit 48
        if [ -f "$p" ]; then chmod --reference="$p" -- "$tmp" || exit 48; fi
        mv -T -- "$tmp" "$p"
        ;;
    mkdir)
        if [ "$3" = 1 ]; then exec mkdir -p -- "$p"; fi
        exec mkdir -- "$p"
        ;;
    remove)
        [ -e "$p" ] || [ -L "$p" ] || exit 44
        if [ "$3" = 1 ]; then exec rm -r -- "$p"; fi
        if [ -d "$p" ] && [ ! -L "$p" ]; then exec rmdir -- "$p"; fi
        exec rm -- "$p"
        ;;
    rename)
        [ -e "$p" ] || [ -L "$p" ] || exit 44
        exec mv -T -- "$p" "$3"
        ;;
esac
"#;

fn flag(value: bool) -> &'static str {
    if value { "1" } else { "0" }
}

async fn docker_write(
    target: &DockerTarget,
    user: Option<&str>,
    path: &str,
    data: &[u8],
    append: bool,
    parents: bool,
) -> Result<(), ExecutionError> {
    forbid_root(path)?;
    docker_file(
        target,
        user,
        &["write", path, flag(append), flag(parents)],
        data,
    )
    .await?;
    Ok(())
}

async fn docker_file(
    target: &DockerTarget,
    user: Option<&str>,
    arguments: &[&str],
    data: &[u8],
) -> Result<Vec<u8>, ExecutionError> {
    let mut child = target
        .exec(user, !data.is_empty())
        .args(["/bin/sh", "-c", DOCKER_FILES, "mock-space"])
        .args(arguments)
        .stdin(if data.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or(ExecutionError::FileOperation)?;
    let mut bytes = Vec::new();
    let write = async move {
        if let Some(mut stdin) = stdin {
            stdin.write_all(data).await?;
        }
        Ok::<_, io::Error>(())
    };
    let read = async {
        stdout
            .take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .await
    };
    let (sent, received, status) = timeout(Duration::from_secs(30), async {
        tokio::join!(write, read, child.wait())
    })
    .await
    .map_err(io::Error::other)?;
    match status?.code() {
        Some(0) => {}
        Some(44) => return Err(io::Error::from(io::ErrorKind::NotFound).into()),
        _ => return Err(ExecutionError::FileOperation),
    }
    sent?;
    received?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(ExecutionError::FileOperation);
    }
    Ok(bytes)
}

fn docker_entries(bytes: &[u8]) -> Result<Vec<FileInfo>, ExecutionError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ExecutionError::FileOperation)?;
    let data = text.strip_suffix('\0').unwrap_or(text);
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let fields: Vec<_> = data.split('\0').collect();
    let (entries, remainder) = fields.as_chunks::<9>();
    if !remainder.is_empty() || entries.len() > MAX_LIST_ENTRIES {
        return Err(ExecutionError::FileOperation);
    }
    entries
        .iter()
        .map(
            |[mode, bytes, modified, uid, gid, links, kind, path, link]| {
                let modified = modified
                    .split('.')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .and_then(|s| Timestamp::from_second(s).ok());
                Ok(FileInfo {
                    path: (*path).to_owned(),
                    name: path
                        .rsplit('/')
                        .next()
                        .filter(|name| !name.is_empty())
                        .unwrap_or("/")
                        .to_owned(),
                    file_type: match *kind {
                        "f" => FileType::File,
                        "d" => FileType::Directory,
                        "l" => FileType::Symlink,
                        _ => FileType::Other,
                    },
                    size_bytes: bytes.parse().map_err(|_| ExecutionError::FileOperation)?,
                    mode: u32::from_str_radix(mode, 8)
                        .map_err(|_| ExecutionError::FileOperation)?,
                    modified_at: modified.map(|time| time.to_string()),
                    owner_uid: uid.parse().map_err(|_| ExecutionError::FileOperation)?,
                    owner_gid: gid.parse().map_err(|_| ExecutionError::FileOperation)?,
                    symlink_target: (!link.is_empty()).then(|| (*link).to_owned()),
                    link_count: links.parse().ok(),
                })
            },
        )
        .collect()
}
