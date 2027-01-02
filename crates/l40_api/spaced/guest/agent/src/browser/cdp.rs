mod download;
mod input;
mod origins;
mod session;
mod storage;
mod transport;

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use pplx_space_spaced_guest_ui_model::{
    BrowserAction, BrowserActionRequest, BrowserActionResponse, BrowserArtifact, ToolError,
    ToolErrorCode, Viewport,
};
use serde_json::{Value, json};
use tokio::{sync::Mutex, time};
use tokio_util::sync::CancellationToken;

use super::BrowserBackend;
use crate::{
    egress_proxy::{EgressProxy, require_synced_policy},
    error,
};

pub(crate) use self::{
    input::{HeldInputs, Interaction, Key, PageIdentity, Point, locate},
    origins::OriginIndex,
    session::{Page, evaluate, http_origin, session_expired},
    transport::{CdpError, Connection},
};

pub struct CdpConfig {
    pub endpoint: SocketAddrV4,
    pub chromium_uid: u32,
    pub download_dir: PathBuf,
    pub origins_dir: PathBuf,
}

pub struct CdpBrowser {
    config: CdpConfig,
    pub(crate) http: reqwest::Client,
    origins: OriginIndex,
    pub(crate) connection: Mutex<Option<Arc<Connection>>>,
    state: Mutex<BrowserState>,
    egress: EgressProxy,
}

#[derive(Default)]
struct BrowserState {
    pages: HashMap<PageIdentity, Arc<Page>>,
    viewports: HashMap<PageIdentity, Viewport>,
    inputs: HeldInputs,
}

impl CdpBrowser {
    #[cfg(test)]
    pub fn new(config: CdpConfig) -> Result<Self, ToolError> {
        let egress = EgressProxy::new("").map_err(|_| {
            error(
                ToolErrorCode::GuestError,
                "could not initialize browser egress policy",
            )
        })?;
        Self::new_with_egress(config, egress)
    }

    pub fn new_with_egress(config: CdpConfig, egress: EgressProxy) -> Result<Self, ToolError> {
        if config.endpoint.ip() != &Ipv4Addr::LOCALHOST || config.endpoint.port() == 0 {
            return Err(error(
                ToolErrorCode::InvalidInput,
                "CDP endpoint must be IPv4 loopback",
            ));
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|_| {
                error(
                    ToolErrorCode::GuestError,
                    "could not initialize CDP discovery client",
                )
            })?;
        Ok(Self {
            origins: OriginIndex(config.origins_dir.clone()),
            config,
            http,
            connection: Mutex::default(),
            state: Mutex::default(),
            egress,
        })
    }

    #[cfg(test)]
    pub(crate) fn egress(&self) -> &EgressProxy {
        &self.egress
    }

    async fn connection(&self, cancel: &CancellationToken) -> Result<Arc<Connection>, ToolError> {
        tokio::select! {
            _ = cancel.cancelled() => Err(CdpError::Cancelled.into()),
            result = async {
                let mut cached = self.connection.lock().await;
                if let Some(connection) = cached.as_ref().filter(|connection| connection.connected()) {
                    return Ok(connection.clone());
                }
                let connection = Arc::new(Connection::connect(
                    &self.http, self.config.endpoint, self.config.chromium_uid,
                ).await?);
                self.recover(&connection, cancel).await?;
                *cached = Some(connection.clone());
                Ok(connection)
            } => result,
        }
    }

    pub(crate) async fn recover(
        &self,
        connection: &Connection,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        let live = session::live_contexts(connection, cancel).await?;
        for context in &live {
            download::deny(connection, context, cancel).await?;
        }
        self.origins.retain(&live).await
    }

    async fn discovery(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(Arc<Connection>, Vec<session::Target>), ToolError> {
        let mut connection = self.connection(cancel).await?;
        // Only the read-only target census can reconnect and retry. Each action
        // command uses the original connection and is submitted at most once.
        let targets = match session::targets(&connection, cancel).await {
            Err(CdpError::Disconnected) => {
                let mut cached = self.connection.lock().await;
                if cached
                    .as_ref()
                    .is_some_and(|cached| Arc::ptr_eq(cached, &connection))
                {
                    *cached = None;
                }
                drop(cached);
                connection = self.connection(cancel).await?;
                session::targets(&connection, cancel).await?
            }
            result => result?,
        };
        Ok((connection, targets))
    }

    async fn run(
        &self,
        request: BrowserActionRequest,
        cancel: &CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        let mut state = tokio::select! {
            _ = cancel.cancelled() => return Err(CdpError::Cancelled.into()),
            state = self.state.lock() => state,
        };
        let (connection, targets) = self.discovery(cancel).await?;
        state.discover(&connection, &targets);
        let BrowserActionRequest {
            context_id,
            page_id,
            action,
            ..
        } = request;

        if let BrowserAction::CreateContext { viewport } = action {
            return self
                .new_context(&mut state, connection, viewport, cancel)
                .await;
        }

        let context = context_id
            .ok_or_else(|| error(ToolErrorCode::InvalidInput, "browser context is required"))?;
        session::validate_identifier(&context)?;
        if !targets
            .iter()
            .any(|target| target.browser_context_id.as_deref() == Some(&context))
        {
            session::context_exists(&connection, &context, cancel).await?;
        }

        let origins = self
            .origins
            .observe(
                &context,
                targets
                    .iter()
                    .filter(|target| {
                        target.target_type == "page"
                            && target.browser_context_id.as_deref() == Some(&context)
                    })
                    .map(|target| target.url.as_str()),
            )
            .await?;

        if let BrowserAction::NewTab { viewport } = action {
            return self
                .new_tab(&mut state, connection, &context, viewport, cancel)
                .await;
        }

        let identity = if page_id.is_none()
            && matches!(
                action,
                BrowserAction::CloseContext
                    | BrowserAction::ListDownloads
                    | BrowserAction::ExportStorageState
                    | BrowserAction::ImportStorageState { .. }
            ) {
            None
        } else {
            Some(session::find_target(
                &targets,
                &context,
                page_id.as_deref(),
            )?)
        };
        let page = if let Some(identity) = identity {
            Some(
                state
                    .page(connection.clone(), identity, true, cancel)
                    .await?,
            )
        } else {
            None
        };

        let (mut result, artifacts) = match action {
            BrowserAction::CloseContext => {
                session::close_context(&connection, &context, cancel).await?;
                state.forget_context(&context);
                download::remove_context(&self.config.download_dir, &context).await?;
                self.origins.remove(&context).await?;
                return Ok(response(
                    Some(context),
                    None,
                    json!({ "closed": true }),
                    Vec::new(),
                ));
            }
            BrowserAction::ListDownloads => (
                download::list(&self.config.download_dir, &context).await?,
                Vec::new(),
            ),
            BrowserAction::ExportStorageState => (
                storage::export(connection, &context, &origins, cancel).await?,
                Vec::new(),
            ),
            BrowserAction::ImportStorageState { storage_state } => {
                let imported = storage::import(connection, &context, storage_state, cancel).await?;
                self.origins
                    .observe(&context, imported.iter().map(String::as_str))
                    .await?;
                (json!({ "imported": true }), Vec::new())
            }
            action => {
                let page = page.as_deref().ok_or_else(session_expired)?;
                self.page_action(&mut state, page, action, cancel).await?
            }
        };

        if result.is_null() {
            result = json!({ "ok": true });
        }
        let page = page.map(|page| page.identity.target.clone());
        Ok(response(Some(context), page, result, artifacts))
    }

    async fn new_context(
        &self,
        state: &mut BrowserState,
        connection: Arc<Connection>,
        viewport: Option<Viewport>,
        cancel: &CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        let context = session::create_context(&connection, cancel).await?;
        let result = async {
            download::deny(&connection, &context, cancel).await?;
            self.new_tab(state, connection.clone(), &context, viewport, cancel)
                .await
        }
        .await;
        if result.is_err() {
            let cleanup = time::timeout(
                Duration::from_secs(2),
                session::close_context(&connection, &context, &CancellationToken::new()),
            )
            .await;
            state.forget_context(&context);
            if !matches!(cleanup, Ok(Ok(()))) {
                return Err(error(
                    ToolErrorCode::OutcomeUnknown,
                    "browser context cleanup could not be confirmed",
                ));
            }
        }
        result
    }

    async fn new_tab(
        &self,
        state: &mut BrowserState,
        connection: Arc<Connection>,
        context: &str,
        viewport: Option<Viewport>,
        cancel: &CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        let identity = session::create_target(&connection, context, false, cancel).await?;
        let page = state
            .page(connection.clone(), identity.clone(), true, cancel)
            .await;
        let result = async {
            let page = page?;
            if let Some(viewport) = viewport {
                page.viewport(viewport, cancel).await?;
                state.viewports.insert(identity.clone(), viewport);
            }
            Ok(response(
                Some(context.into()),
                Some(identity.target.clone()),
                json!({ "url": "about:blank", "title": "" }),
                Vec::new(),
            ))
        }
        .await;
        if result.is_err() {
            state.pages.remove(&identity);
            let closed = time::timeout(
                Duration::from_secs(2),
                connection.call(
                    None,
                    "Target.closeTarget",
                    json!({ "targetId": identity.target }),
                    &CancellationToken::new(),
                ),
            )
            .await;
            if !matches!(closed, Ok(Ok(ref value)) if value.get("success") == Some(&serde_json::Value::Bool(true)))
            {
                return Err(error(
                    ToolErrorCode::OutcomeUnknown,
                    "browser tab cleanup could not be confirmed",
                ));
            }
        }
        result
    }

    async fn page_action(
        &self,
        state: &mut BrowserState,
        page: &Page,
        action: BrowserAction,
        cancel: &CancellationToken,
    ) -> Result<(Value, Vec<BrowserArtifact>), ToolError> {
        let mut artifacts = Vec::new();
        let result = match action {
            BrowserAction::Navigate { url } => {
                if url != "about:blank" && http_origin(&url).is_none() {
                    return Err(error(
                        ToolErrorCode::PolicyDenied,
                        "browser navigation requires an HTTP or HTTPS URL",
                    ));
                }
                if let Err(failure) = page.navigate(&url, cancel).await {
                    if failure.code == ToolErrorCode::Cancelled {
                        confirm_cleanup(page, "Page.stopLoading").await?;
                    }
                    return Err(failure);
                }
                let target = page.metadata(cancel).await?;
                self.origins
                    .observe(&page.identity.context, std::iter::once(target.url.as_str()))
                    .await?;
                json!({ "url": target.url, "title": target.title })
            }
            BrowserAction::Click { selector } => {
                let point = locate(page, &selector, Interaction::Pointer, cancel).await?;
                state.inputs.click(page, point, cancel).await?;
                Value::Null
            }
            BrowserAction::Type {
                selector,
                text,
                mode,
                delay_ms,
                clear_first,
                submit,
            } => {
                let point = locate(page, &selector, Interaction::Edit, cancel).await?;
                state.inputs.click(page, point, cancel).await?;
                if clear_first {
                    state.inputs.press(page, "Control+a", cancel).await?;
                    state.inputs.press(page, "Backspace", cancel).await?;
                }
                state
                    .inputs
                    .type_text(page, &text, mode, delay_ms, cancel)
                    .await?;
                if submit {
                    state.inputs.press(page, "Enter", cancel).await?;
                }
                Value::Null
            }
            BrowserAction::Select { selector, values } => {
                locate(page, &selector, Interaction::Select(&values), cancel).await?;
                Value::Null
            }
            BrowserAction::Press { key, selector } | BrowserAction::KeyCombo { key, selector } => {
                if let Some(selector) = selector {
                    let point = locate(page, &selector, Interaction::Pointer, cancel).await?;
                    state.inputs.click(page, point, cancel).await?;
                }
                state.inputs.press(page, &key, cancel).await?;
                Value::Null
            }
            BrowserAction::KeyDown { key } => {
                state
                    .inputs
                    .key_down(page, Key::parse(&key)?, cancel)
                    .await?;
                Value::Null
            }
            BrowserAction::KeyUp { key } => {
                state
                    .inputs
                    .key_up(page, &Key::parse(&key)?, cancel)
                    .await?;
                Value::Null
            }
            BrowserAction::Scroll { dx, dy, selector } => {
                let point = if let Some(selector) = selector {
                    locate(page, &selector, Interaction::Pointer, cancel).await?
                } else {
                    let viewport = page
                        .call("Page.getLayoutMetrics", json!({}), cancel)
                        .await?;
                    let view = &viewport
                        .get("cssVisualViewport")
                        .unwrap_or(&serde_json::Value::Null);
                    let x = view
                        .get("clientWidth")
                        .unwrap_or(&serde_json::Value::Null)
                        .as_f64()
                        .ok_or(CdpError::Response)?
                        / 2.0;
                    let y = view
                        .get("clientHeight")
                        .unwrap_or(&serde_json::Value::Null)
                        .as_f64()
                        .ok_or(CdpError::Response)?
                        / 2.0;
                    Point::new(x, y)
                };
                state.inputs.scroll(page, point, dx, dy, cancel).await?;
                Value::Null
            }
            BrowserAction::Evaluate { expression } => {
                let result = evaluate(page, expression, true, cancel).await;
                if result
                    .as_ref()
                    .is_err_and(|failure| failure.code == ToolErrorCode::Cancelled)
                {
                    confirm_cleanup(page, "Runtime.terminateExecution").await?;
                }
                json!({ "value": result? })
            }
            BrowserAction::Screenshot { full_page } => {
                let data_base64 = page.screenshot(full_page, cancel).await?;
                artifacts.push(BrowserArtifact::Screenshot { data_base64 });
                Value::Null
            }
            BrowserAction::Snapshot => page.snapshot(cancel).await?,
            BrowserAction::Wait {
                selector,
                duration_ms,
            } => {
                wait(page, selector.as_deref(), duration_ms, cancel).await?;
                Value::Null
            }
            BrowserAction::Download { selector } => {
                let artifact = download::capture(
                    page,
                    &self.config.download_dir,
                    &selector,
                    &mut state.inputs,
                    cancel,
                )
                .await?;
                artifacts.push(artifact);
                Value::Null
            }
            BrowserAction::CreateContext { .. }
            | BrowserAction::NewTab { .. }
            | BrowserAction::CloseContext
            | BrowserAction::ListDownloads
            | BrowserAction::ExportStorageState
            | BrowserAction::ImportStorageState { .. } => {
                return Err(error(
                    ToolErrorCode::InvalidInput,
                    "browser action does not target an existing page",
                ));
            }
        };
        Ok((result, artifacts))
    }
}

impl BrowserState {
    fn discover(&mut self, connection: &Arc<Connection>, targets: &[session::Target]) {
        self.pages.retain(|identity, page| {
            Arc::ptr_eq(&page.connection, connection)
                && targets
                    .iter()
                    .any(|target| target.target_id == identity.target)
        });
        self.viewports.retain(|identity, _| {
            targets
                .iter()
                .any(|target| target.target_id == identity.target)
        });
    }

    fn forget_context(&mut self, context: &str) {
        self.pages.retain(|identity, _| identity.context != context);
        self.viewports
            .retain(|identity, _| identity.context != context);
        self.inputs
            .keys
            .retain(|(identity, _)| identity.context != context);
        if self
            .inputs
            .mouse
            .as_ref()
            .is_some_and(|(identity, _)| identity.context == context)
        {
            self.inputs.mouse = None;
        }
    }

    async fn page(
        &mut self,
        connection: Arc<Connection>,
        identity: PageIdentity,
        front: bool,
        cancel: &CancellationToken,
    ) -> Result<Arc<Page>, ToolError> {
        if let Some(page) = self.pages.get(&identity) {
            if front {
                page.call("Page.bringToFront", json!({}), cancel).await?;
            }
            return Ok(page.clone());
        }
        let page = Page::attach(connection, identity.clone(), cancel).await?;
        let result = async {
            page.initialize(front, cancel).await?;
            if let Some(viewport) = self.viewports.get(&identity) {
                page.viewport(*viewport, cancel).await?;
            }
            Ok::<_, ToolError>(())
        }
        .await;
        if let Err(error) = result {
            page.close().await;
            return Err(error);
        }
        let page = Arc::new(page);
        self.pages.insert(identity, page.clone());
        Ok(page)
    }
}

#[async_trait]
impl BrowserBackend for CdpBrowser {
    async fn health(&self) -> Result<(), ToolError> {
        let cancel = CancellationToken::new();
        let connection = self.connection(&cancel).await?;
        connection
            .call(None, "Browser.getVersion", json!({}), &cancel)
            .await?;
        Ok(())
    }

    async fn execute(
        &self,
        request: BrowserActionRequest,
        cancel: CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        require_synced_policy(&self.egress)?;
        self.run(request, &cancel).await
    }

    async fn release_held_keys(&self) -> Result<(), ToolError> {
        let mut state = self.state.lock().await;
        if state.inputs.keys.is_empty() && state.inputs.mouse.is_none() {
            return Ok(());
        }
        let cancel = CancellationToken::new();
        let (connection, targets) = self.discovery(&cancel).await?;
        state.discover(&connection, &targets);
        if let Some((identity, point)) = state.inputs.mouse.clone() {
            if targets
                .iter()
                .any(|target| target.target_id == identity.target)
            {
                let page = state
                    .page(connection.clone(), identity, false, &cancel)
                    .await?;
                state.inputs.release_mouse(&page, point, &cancel).await?;
            } else {
                state.inputs.mouse = None;
            }
        }
        for (identity, key) in state.inputs.keys.clone().into_iter().rev() {
            if targets
                .iter()
                .any(|target| target.target_id == identity.target)
            {
                let page = state
                    .page(connection.clone(), identity, false, &cancel)
                    .await?;
                state.inputs.key_up(&page, &key, &cancel).await?;
            } else {
                state.inputs.keys.retain(|(held, _)| *held != identity);
            }
        }
        Ok(())
    }
}

impl From<CdpError> for ToolError {
    fn from(value: CdpError) -> Self {
        match value {
            CdpError::Listener => error(
                ToolErrorCode::SandboxUnavailable,
                "CDP listener ownership could not be verified",
            ),
            CdpError::Disconnected => error(
                ToolErrorCode::OutcomeUnknown,
                "Chromium connection was lost",
            ),
            CdpError::Timeout => error(
                ToolErrorCode::OutcomeUnknown,
                "Chromium did not acknowledge the command",
            ),
            CdpError::Cancelled => error(ToolErrorCode::Cancelled, "browser action cancelled"),
            CdpError::Rejected(_) => {
                error(ToolErrorCode::GuestError, "Chromium rejected the command")
            }
            CdpError::Response => error(ToolErrorCode::GuestError, "invalid Chromium response"),
        }
    }
}

fn response(
    context_id: Option<String>,
    page_id: Option<String>,
    result: Value,
    artifacts: Vec<BrowserArtifact>,
) -> BrowserActionResponse {
    BrowserActionResponse {
        context_id,
        page_id,
        result,
        artifacts,
    }
}

async fn confirm_cleanup(page: &Page, command: &'static str) -> Result<(), ToolError> {
    if !matches!(
        time::timeout(
            Duration::from_secs(2),
            page.call(command, json!({}), &CancellationToken::new())
        )
        .await,
        Ok(Ok(_))
    ) {
        return Err(error(
            ToolErrorCode::OutcomeUnknown,
            "browser action cleanup could not be confirmed",
        ));
    }
    Ok(())
}

async fn wait(
    page: &Page,
    selector: Option<&str>,
    duration_ms: Option<u64>,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    match (selector, duration_ms) {
        (Some(selector), Some(duration_ms)) => {
            time::timeout(
                Duration::from_millis(duration_ms),
                locate(page, selector, Interaction::Visible, cancel),
            )
            .await
            .map_err(|_| error(ToolErrorCode::Timeout, "browser wait expired"))??;
            Ok(())
        }
        (Some(selector), None) => locate(page, selector, Interaction::Visible, cancel)
            .await
            .map(|_| ()),
        (None, Some(duration_ms)) => {
            tokio::select! {
                _ = cancel.cancelled() => Err(CdpError::Cancelled.into()),
                _ = time::sleep(Duration::from_millis(duration_ms)) => Ok(()),
            }
        }
        (None, None) => Err(error(
            ToolErrorCode::InvalidInput,
            "browser wait requires a selector or duration",
        )),
    }
}

#[cfg(test)]
mod tests;
