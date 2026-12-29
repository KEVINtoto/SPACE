use std::{
    collections::BTreeSet,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use pplx_space_spaced_guest_ui_model::{ToolError, ToolErrorCode};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};
use uuid::Uuid;

use crate::error;

use super::session::{http_origin, validate_identifier};

pub(super) const MAX_ORIGINS: usize = 128;
const MAX_ORIGIN_BYTES: usize = 512;
const MAX_INDEX_BYTES: usize = MAX_ORIGINS * (MAX_ORIGIN_BYTES + 3) + 2;

pub(crate) struct OriginIndex(pub PathBuf);

impl OriginIndex {
    pub async fn observe<'a>(
        &self,
        context: &str,
        urls: impl Iterator<Item = &'a str>,
    ) -> Result<BTreeSet<String>, ToolError> {
        validate_identifier(context)?;
        let path = self.0.join(context);
        let mut origins = read(&path).await?;
        let previous = origins.len();
        for origin in urls.filter_map(http_origin) {
            if origin.len() <= MAX_ORIGIN_BYTES && origins.len() < MAX_ORIGINS {
                origins.insert(origin);
            }
        }
        if origins.len() != previous {
            self.replace(&path, &origins).await?;
        }
        Ok(origins)
    }

    pub async fn remove(&self, context: &str) -> Result<(), ToolError> {
        validate_identifier(context)?;
        remove_file(&self.0.join(context)).await
    }

    pub async fn retain(&self, live: &[String]) -> Result<(), ToolError> {
        let mut files = match fs::read_dir(&self.0).await {
            Ok(files) => files,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(index_io()),
        };
        while let Some(file) = files.next_entry().await.map_err(|_| index_io())? {
            let name = file.file_name();
            if let Some(name) = name.to_str()
                && validate_identifier(name).is_ok()
                && !live.iter().any(|context| context == name)
                && file.file_type().await.map_err(|_| index_io())?.is_file()
            {
                // An interrupted replacement also uses a name outside live context IDs.
                remove_file(&file.path()).await?;
            }
        }
        Ok(())
    }

    async fn replace(&self, path: &Path, origins: &BTreeSet<String>) -> Result<(), ToolError> {
        fs::create_dir_all(&self.0).await.map_err(|_| index_io())?;
        let contents = serde_json::to_vec(origins).map_err(|_| index_io())?;
        let temp = self.0.join(format!("tmp-{}", Uuid::now_v7()));
        let result = async {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            let mut file = options.open(&temp).await?;
            file.write_all(&contents).await?;
            file.sync_data().await?;
            fs::rename(&temp, path).await
        }
        .await;
        if result.is_err() {
            let _ = fs::remove_file(&temp).await;
            return Err(index_io());
        }
        Ok(())
    }
}

async fn read(path: &Path) -> Result<BTreeSet<String>, ToolError> {
    let file = match fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(_) => return Err(index_io()),
    };
    let mut contents = Vec::new();
    file.take(MAX_INDEX_BYTES as u64 + 1)
        .read_to_end(&mut contents)
        .await
        .map_err(|_| index_io())?;
    if contents.len() > MAX_INDEX_BYTES {
        return Err(index_io());
    }
    let origins = serde_json::from_slice::<BTreeSet<String>>(&contents).map_err(|_| index_io())?;
    if origins.len() > MAX_ORIGINS
        || origins.iter().any(|origin| {
            origin.len() > MAX_ORIGIN_BYTES || http_origin(origin).as_deref() != Some(origin)
        })
    {
        return Err(index_io());
    }
    Ok(origins)
}

async fn remove_file(path: &Path) -> Result<(), ToolError> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(index_io()),
    }
}

fn index_io() -> ToolError {
    error(
        ToolErrorCode::GuestError,
        "browser storage origin metadata is unavailable",
    )
}
