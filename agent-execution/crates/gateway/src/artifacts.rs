use std::{
    io,
    path::{Path, PathBuf},
};

use agent_sandbox_protocol::{ArtifactRef, policy::MAX_FILE_BYTES};
use async_trait::async_trait;
use bytes::Bytes;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::store::{Store, StoreError, make_private_dir};

pub struct Artifact {
    pub reference: ArtifactRef,
    pub data: Bytes,
}

#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error("artifact not found")]
    Missing,
    #[error("artifact exceeds the file limit")]
    Limit,
    #[error("artifact content differs from its metadata")]
    Corrupt,
    #[error("unable to access the artifact file")]
    Io(#[from] io::Error),
    #[error("unable to access artifact metadata")]
    Store(#[from] StoreError),
    #[error("artifact write task ended")]
    Task(#[from] tokio::task::JoinError),
}

#[async_trait]
pub trait ArtifactStore: Send + Sync {
    async fn put(
        &self,
        tenant: &str,
        data: Bytes,
        guest_path: &str,
    ) -> Result<ArtifactRef, ArtifactError>;
    async fn metadata(&self, tenant: &str, id: &str) -> Result<ArtifactRef, ArtifactError>;
    async fn read(&self, tenant: &str, id: &str) -> Result<Artifact, ArtifactError>;
}

pub(crate) struct LocalArtifacts {
    store: Store,
    blobs: PathBuf,
}

impl LocalArtifacts {
    pub(crate) async fn open(store: Store, root: &Path) -> Result<Self, ArtifactError> {
        let blobs = root.join("artifacts").join("blobs");
        let directory = blobs.clone();
        tokio::task::spawn_blocking(move || make_private_dir(&directory)).await??;
        Ok(Self { store, blobs })
    }
}

#[async_trait]
impl ArtifactStore for LocalArtifacts {
    async fn put(
        &self,
        tenant: &str,
        data: Bytes,
        guest_path: &str,
    ) -> Result<ArtifactRef, ArtifactError> {
        let size = data.len();
        if size > MAX_FILE_BYTES {
            return Err(ArtifactError::Limit);
        }
        let directory = self.blobs.clone();
        let sha256 = tokio::task::spawn_blocking(move || publish_blob(&directory, &data)).await??;
        let artifact = ArtifactRef {
            artifact_id: format!("art_{}", Uuid::now_v7()),
            sha256,
            mime_type: mime_guess::from_path(guest_path)
                .first_or_octet_stream()
                .to_string(),
            size_bytes: size as u64,
        };
        self.store.insert_artifact(tenant, &artifact).await?;
        Ok(artifact)
    }

    async fn metadata(&self, tenant: &str, id: &str) -> Result<ArtifactRef, ArtifactError> {
        self.store
            .artifact(tenant, id)
            .await?
            .ok_or(ArtifactError::Missing)
    }

    async fn read(&self, tenant: &str, id: &str) -> Result<Artifact, ArtifactError> {
        use tokio::io::AsyncReadExt;
        let reference = self.metadata(tenant, id).await?;
        if reference.sha256.len() != 64
            || !reference
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || reference.size_bytes > MAX_FILE_BYTES as u64
        {
            return Err(ArtifactError::Corrupt);
        }
        let mut reader = tokio::fs::File::open(self.blobs.join(&reference.sha256))
            .await?
            .take(reference.size_bytes + 1);
        let mut data = Vec::new();
        reader.read_to_end(&mut data).await?;
        if data.len() as u64 != reference.size_bytes
            || hex::encode(Sha256::digest(&data)) != reference.sha256
        {
            return Err(ArtifactError::Corrupt);
        }
        Ok(Artifact {
            reference,
            data: data.into(),
        })
    }
}

fn publish_blob(directory: &Path, data: &[u8]) -> io::Result<String> {
    use std::io::Write;
    let digest = hex::encode(Sha256::digest(data));
    let target = directory.join(&digest);
    if !target.exists() {
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(data)?;
        temporary.as_file().sync_all()?;
        match temporary.persist_noclobber(&target) {
            Ok(_) => std::fs::File::open(directory)?.sync_all()?,
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.error),
        }
    }
    Ok(digest)
}
