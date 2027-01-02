use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use pplx_space_spaced_guest_ui_model::{BrowserArtifact, ToolError, ToolErrorCode};
use serde_json::{Value, json};
use tokio::{fs, time};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::error;

use super::{
    input::{HeldInputs, Interaction, locate},
    session::{Page, child_frames, next_event, validate_identifier},
    transport::{CdpError, Connection},
};

const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_CONTEXT: u64 = 32 * 1024 * 1024;
const MAX_STAGED_FILES: usize = 128;

pub(crate) async fn deny(
    connection: &Connection,
    context: &str,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    connection
        .call(
            None,
            "Browser.setDownloadBehavior",
            json!({
                "browserContextId": context, "behavior": "deny", "eventsEnabled": true
            }),
            cancel,
        )
        .await?;
    Ok(())
}

pub(crate) async fn capture(
    page: &Page,
    root: &Path,
    selector: &str,
    inputs: &mut HeldInputs,
    cancel: &CancellationToken,
) -> Result<BrowserArtifact, ToolError> {
    let directory = prepare_directory(root, &page.identity.context).await?;
    let mut entries = entries(&directory).await?;
    if entries.len() >= MAX_STAGED_FILES
        || entries.iter().map(|(_, size)| size).sum::<u64>() >= MAX_CONTEXT
    {
        return Err(download_quota());
    }
    let point = locate(page, selector, Interaction::Pointer, cancel).await?;
    let frames = child_frames(&page.frame_tree(cancel).await?);
    let mut events = page.connection.events();
    let mut download = None;
    let result = async {
        page.connection.call(None, "Browser.setDownloadBehavior", json!({
            "browserContextId": page.identity.context,
            "behavior": "allowAndName",
            "downloadPath": directory,
            "eventsEnabled": true
        }), cancel).await?;
        inputs.click(page, point, cancel).await?;

        let mut poll = time::interval(Duration::from_millis(100));
        poll.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = poll.tick() => {
                    entries = self::entries(&directory).await?;
                    if entries.iter().any(|(_, size)| *size > MAX_FILE)
                        || entries.iter().map(|(_, size)| size).sum::<u64>() > MAX_CONTEXT {
                        return Err(download_quota());
                    }
                }
                event = next_event(&mut events, cancel) => {
                    let Some(event) = event? else { continue };
                    match event.method.as_str() {
                        "Browser.downloadWillBegin" => {
                            let Some(frame) = event.params.get("frameId").unwrap_or(&serde_json::Value::Null).as_str() else { continue };
                            if !frames.contains(frame) { continue; }
                            let Some(id) = event.params.get("guid").unwrap_or(&serde_json::Value::Null).as_str().and_then(file_id) else {
                                return Err(CdpError::Response.into());
                            };
                            if download.is_some() {
                                cancel_download(page, &directory, &id).await?;
                                continue;
                            }
                            let filename = display_name(event.params.get("suggestedFilename").unwrap_or(&serde_json::Value::Null).as_str());
                            download = Some((id, filename));
                        }
                        "Browser.downloadProgress" => {
                            let Some((id, name)) = download.as_ref() else { continue };
                            if event.params.get("guid").unwrap_or(&serde_json::Value::Null) != id.as_str() { continue; }
                            if event.params.get("receivedBytes").unwrap_or(&serde_json::Value::Null).as_f64().unwrap_or_default() > MAX_FILE as f64
                                || event.params.get("totalBytes").unwrap_or(&serde_json::Value::Null).as_f64().unwrap_or_default() > MAX_FILE as f64 {
                                return Err(download_quota());
                            }
                            match event.params.get("state").unwrap_or(&serde_json::Value::Null).as_str() {
                                Some("completed") => {
                                    verify_download(&directory, id, cancel).await?;
                                    return Ok(BrowserArtifact::Download { file_id: id.clone(), name: name.clone() });
                                }
                                Some("canceled") => return Err(error(ToolErrorCode::GuestError, "Chromium cancelled the download")),
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }.await;

    let cleanup = CancellationToken::new();
    if let Err(error) = deny(&page.connection, &page.identity.context, &cleanup).await {
        if let Some((id, _)) = download.as_ref() {
            let _ = cancel_download(page, &directory, id).await;
        }
        return Err(error);
    }
    if result.is_err() {
        if let Some((id, _)) = download.as_ref() {
            cancel_download(page, &directory, id).await?;
        }
        // Chromium may emit the begin event after cancellation interrupts the click call.
        // This context accepts downloads only while the capture is active.
        while let Ok(event) = events.try_recv() {
            if event.method == "Browser.downloadWillBegin"
                && event
                    .params
                    .get("frameId")
                    .unwrap_or(&serde_json::Value::Null)
                    .as_str()
                    .is_some_and(|frame| frames.contains(frame))
                && let Some(id) = event
                    .params
                    .get("guid")
                    .unwrap_or(&serde_json::Value::Null)
                    .as_str()
                    .and_then(file_id)
            {
                cancel_download(page, &directory, &id).await?;
            }
        }
    }
    result
}

pub(crate) async fn list(root: &Path, context: &str) -> Result<Value, ToolError> {
    validate_identifier(context)?;
    let entries = entries(&root.join(context)).await?;
    Ok(json!({
        "downloads": entries.into_iter()
            .filter(|(id, _)| file_id(id).is_some())
            .map(|(id, size)| json!({ "file_id": id, "size_bytes": size }))
            .collect::<Vec<_>>()
    }))
}

pub(crate) async fn remove_context(root: &Path, context: &str) -> Result<(), ToolError> {
    validate_identifier(context)?;
    match fs::remove_dir_all(root.join(context)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(download_io()),
    }
}

async fn prepare_directory(root: &Path, context: &str) -> Result<PathBuf, ToolError> {
    validate_identifier(context)?;
    let directory = root.join(context);
    let metadata = fs::symlink_metadata(root)
        .await
        .map_err(|_| download_io())?;
    if !metadata.is_dir() {
        return Err(download_io());
    }
    let create = directory.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o770);
        }
        builder.create(create)
    })
    .await
    .map_err(|_| download_io())?;
    match result {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o2770))
                    .await
                    .map_err(|_| download_io())?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(download_io()),
    }
    if !fs::symlink_metadata(&directory)
        .await
        .map_err(|_| download_io())?
        .is_dir()
    {
        return Err(download_io());
    }
    Ok(directory)
}

async fn entries(directory: &Path) -> Result<Vec<(String, u64)>, ToolError> {
    let mut files = match fs::read_dir(directory).await {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(download_io()),
    };
    let mut result = Vec::new();
    while let Some(entry) = files.next_entry().await.map_err(|_| download_io())? {
        if !entry
            .file_type()
            .await
            .map_err(|_| download_io())?
            .is_file()
        {
            continue;
        }
        let metadata = match entry.metadata().await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(download_io()),
        };
        result.push((entry.file_name().to_string_lossy().into(), metadata.len()));
        if result.len() > MAX_STAGED_FILES {
            return Err(download_quota());
        }
    }
    Ok(result)
}

async fn verify_download(
    directory: &Path,
    id: &str,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    for _ in 0..10 {
        let entries = entries(directory).await?;
        if let Some((_, bytes)) = entries.iter().find(|(entry, _)| entry == id) {
            if *bytes > MAX_FILE || entries.iter().map(|(_, size)| size).sum::<u64>() > MAX_CONTEXT
            {
                return Err(download_quota());
            }
            return Ok(());
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(CdpError::Cancelled.into()),
            _ = time::sleep(Duration::from_millis(50)) => {}
        }
    }
    Err(download_io())
}

async fn cancel_download(page: &Page, directory: &Path, id: &str) -> Result<(), ToolError> {
    let result = page
        .connection
        .call(
            None,
            "Browser.cancelDownload",
            json!({
                "browserContextId": page.identity.context,
                "guid": id
            }),
            &CancellationToken::new(),
        )
        .await;
    if let Err(error) = result
        && !matches!(error, CdpError::Rejected(_))
    {
        return Err(error.into());
    }
    for path in [
        directory.join(id),
        directory.join(format!("{id}.crdownload")),
    ] {
        match fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(download_io()),
        }
    }
    Ok(())
}

fn file_id(value: &str) -> Option<String> {
    let uuid = value.parse::<Uuid>().ok()?;
    (uuid.to_string().eq_ignore_ascii_case(value)).then(|| value.to_owned())
}

fn display_name(value: Option<&str>) -> String {
    value
        .and_then(|name| name.rsplit(['/', '\\']).next())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .unwrap_or("download")
        .chars()
        .filter(|character| !character.is_control())
        .take(255)
        .collect()
}

fn download_quota() -> ToolError {
    error(
        ToolErrorCode::QuotaExceeded,
        "browser download exceeds staging quota",
    )
}

fn download_io() -> ToolError {
    error(
        ToolErrorCode::GuestError,
        "browser download staging is unavailable",
    )
}
