use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use sha2::{Digest, Sha256};
use tar::{Builder, Header};
use tempfile::NamedTempFile;

use super::Result;

const BINARIES: &[&str] = &["agent-browserd", "agent-computerd", "agent-guest-ctl"];
const GUEST_FILES: &[&str] = &[
    "agent-sandbox.nft",
    "chromium-policy.json",
    "exec-after-init",
    "init.sh",
    "install.sh",
    "launch",
];

pub(super) fn has_source_path(source: &str) -> bool {
    match source.split_once('/') {
        None => matches!(source, "bin" | "guest"),
        Some(("bin", name)) => BINARIES.contains(&name),
        Some(("guest", name)) => GUEST_FILES.contains(&name),
        _ => false,
    }
}

pub(super) fn pack(bin_dir: &Path, guest_dir: &Path, output: &Path) -> Result<String> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = NamedTempFile::new_in(parent)?;
    {
        let mut archive = Builder::new(temporary.as_file_mut());
        let mut machine = None;
        for name in BINARIES {
            let path = bin_dir.join(name);
            let mut binary = open_regular(&path)?;
            let architecture =
                linux_machine(&mut binary).map_err(|err| format!("{}: {err}", path.display()))?;
            if machine
                .replace(architecture)
                .is_some_and(|first| first != architecture)
            {
                return Err("all three binaries must target the same Linux architecture".into());
            }
            append(&mut archive, &format!("bin/{name}"), binary, 0o755)?;
        }
        for name in GUEST_FILES {
            let mode = match *name {
                "agent-sandbox.nft" | "chromium-policy.json" => 0o644,
                _ => 0o755,
            };
            append(
                &mut archive,
                &format!("guest/{name}"),
                open_regular(&guest_dir.join(name))?,
                mode,
            )?;
        }
        archive.finish()?;
    }
    let file = temporary.as_file_mut();
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    file.sync_all()?;
    temporary
        .persist_noclobber(output)
        .map_err(|err| format!("could not create {}: {}", output.display(), err.error))?;
    Ok(hex::encode(hash.finalize()))
}

fn open_regular(path: &Path) -> Result<File> {
    let metadata =
        fs::symlink_metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("{} must be a regular file", path.display()).into());
    }
    Ok(File::open(path)?)
}

fn linux_machine(file: &mut File) -> Result<u16> {
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    let kind = u16::from_le_bytes([header[16], header[17]]);
    let machine = u16::from_le_bytes([header[18], header[19]]);
    if &header[..4] != b"\x7fELF"
        || header[4..7] != [2, 1, 1]
        || !matches!(header[7], 0 | 3)
        || !matches!(kind, 2 | 3)
        || !matches!(machine, 62 | 183)
    {
        return Err("expected a Linux x86_64 or aarch64 ELF executable".into());
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(machine)
}

fn append(archive: &mut Builder<&mut File>, path: &str, file: File, mode: u32) -> io::Result<()> {
    let size = file.metadata()?.len();
    let mut entry = Header::new_ustar();
    entry.set_mode(mode);
    entry.set_mtime(0);
    entry.set_uid(0);
    entry.set_gid(0);
    entry.set_size(size);
    let mut contents = file.take(size);
    archive.append_data(&mut entry, path, &mut contents)?;
    if contents.limit() != 0 || contents.into_inner().read(&mut [0; 1])? != 0 {
        return Err(io::Error::other(format!("{path} changed while packing")));
    }
    Ok(())
}
