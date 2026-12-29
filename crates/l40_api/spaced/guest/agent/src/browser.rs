mod backend;
mod cdp;

pub use backend::BrowserBackend;

use std::sync::Arc;

use pplx_space_spaced_guest_ui_model::{
    BrowserAction, BrowserActionRequest, ToolError, ToolErrorCode,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{browser::cdp::CdpBrowser, error};

pub(crate) struct DefaultBrowserContext {
    browser: Arc<CdpBrowser>,
    context_id: Mutex<Option<String>>,
}

impl DefaultBrowserContext {
    pub(crate) fn new(browser: Arc<CdpBrowser>) -> Self {
        Self {
            browser,
            context_id: Mutex::new(None),
        }
    }

    pub(crate) async fn current(&self) -> Option<String> {
        self.context_id.lock().await.clone()
    }

    pub(crate) async fn invalidate(&self) {
        *self.context_id.lock().await = None;
    }

    pub(crate) async fn ensure(&self, cancel: &CancellationToken) -> Result<String, ToolError> {
        let mut slot = self.context_id.lock().await;
        if let Some(context_id) = slot.clone() {
            let probe = self
                .browser
                .execute(
                    request(Some(&context_id), BrowserAction::Snapshot),
                    cancel.clone(),
                )
                .await;
            match probe {
                Ok(_) => return Ok(context_id),
                Err(error) if error.code == ToolErrorCode::SessionExpired => {
                    *slot = None;
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }

        let created = self
            .browser
            .execute(
                request(None, BrowserAction::CreateContext { viewport: None }),
                cancel.clone(),
            )
            .await?;
        let context_id = created
            .context_id
            .ok_or_else(|| error(ToolErrorCode::GuestError, "browser context was not created"))?;
        *slot = Some(context_id.clone());
        Ok(context_id)
    }
}

fn request(context_id: Option<&str>, action: BrowserAction) -> BrowserActionRequest {
    BrowserActionRequest {
        action_id: Uuid::now_v7(),
        boot_id: Uuid::now_v7(),
        policy_version: "local".into(),
        context_id: context_id.map(str::to_owned),
        page_id: None,
        timeout_ms: 15_000,
        action,
    }
}

#[cfg(test)]
mod tests;
