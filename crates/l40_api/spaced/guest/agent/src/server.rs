use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use pplx_space_net_common::NetworkPolicy;
use pplx_space_spaced_guest_protocol::{
    proto::{
        bridge_guest::desktop_ui_server::{DesktopUi, DesktopUiServer},
        operations::{
            GetUiStatusRequest, GetUiStatusResponse, ObserveUiPart, ObserveUiRequest, UiFrameChunk,
            UiFrameHeader, UiSource, observe_ui_part,
        },
    },
    ui_frame,
};
use pplx_space_spaced_guest_ui_model::{
    BrowserActionRequest, BrowserActionResponse, ComputerActionRequest, ComputerActionResponse,
    ToolError, ToolErrorCode,
};
use sha2::{Digest, Sha256};
use tokio::{
    net::UnixListener,
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc},
};
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::{
    actions::{Actions, Admission, Cancellation, Outcome, ReceiptLookup, StoredReceipt},
    browser::{BrowserBackend, DefaultBrowserContext},
    computer::{CapturedObserve, ComputerBackend, X11Backend},
    egress_proxy::{EgressProxy, PolicyInstallError, require_synced_policy},
};

const CHUNK_BYTES: usize = 64 * 1024;
const STREAM_QUEUE: usize = 2;
const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
#[cfg(test)]
const SYNTHETIC_EPOCH: u64 = 42;

#[derive(Clone)]
pub struct AgentUiService {
    inner: Arc<AgentUiInner>,
}

struct AgentUiInner {
    boot_id: Uuid,
    actions: std::sync::Mutex<Actions>,
    desktop: Mutex<()>,
    observe: ObserveBackend,
    computer: Arc<dyn ComputerBackend>,
    browser: Arc<dyn BrowserBackend>,
    browser_context: Option<DefaultBrowserContext>,
    egress: EgressProxy,
    allowed_uid: u32,
    observe_slot: Arc<Semaphore>,
    producers: ProducerTracker,
}

enum ObserveBackend {
    #[cfg(test)]
    Synthetic(Box<SyntheticDesktop>),
    X11(Arc<X11Backend>),
}

#[cfg(test)]
struct SyntheticDesktop {
    frame: Mutex<crate::computer::RawFrame>,
    history: Mutex<crate::computer::History>,
}

struct ProducerTracker {
    active: AtomicUsize,
    idle: Notify,
}

struct ProducerGuard {
    tracker: Arc<AgentUiInner>,
    _permit: OwnedSemaphorePermit,
}

#[cfg(test)]
struct UnavailableComputer;

#[cfg(test)]
struct UnavailableBrowser;

impl AgentUiService {
    #[cfg(test)]
    pub(crate) fn with_static_frame(frame: crate::computer::RawFrame, allowed_uid: u32) -> Self {
        Self::new(
            ObserveBackend::Synthetic(Box::new(SyntheticDesktop {
                frame: Mutex::new(frame),
                history: Mutex::new(crate::computer::History::new(SYNTHETIC_EPOCH)),
            })),
            Arc::new(UnavailableComputer),
            Arc::new(UnavailableBrowser),
            None,
            local_egress(),
            allowed_uid,
        )
    }

    #[cfg(test)]
    pub(crate) fn with_x11(backend: Arc<X11Backend>, allowed_uid: u32) -> Self {
        let egress = backend.egress().clone();
        Self::new(
            ObserveBackend::X11(Arc::clone(&backend)),
            backend,
            Arc::new(UnavailableBrowser),
            None,
            egress,
            allowed_uid,
        )
    }

    pub(crate) fn with_desktop(
        computer: Arc<X11Backend>,
        browser: Arc<crate::browser::CdpBrowser>,
        egress: EgressProxy,
        allowed_uid: u32,
    ) -> Self {
        Self::new(
            ObserveBackend::X11(Arc::clone(&computer)),
            computer,
            Arc::clone(&browser) as Arc<dyn BrowserBackend>,
            Some(DefaultBrowserContext::new(browser)),
            egress,
            allowed_uid,
        )
    }

    fn new(
        observe: ObserveBackend,
        computer: Arc<dyn ComputerBackend>,
        browser: Arc<dyn BrowserBackend>,
        browser_context: Option<DefaultBrowserContext>,
        egress: EgressProxy,
        allowed_uid: u32,
    ) -> Self {
        let boot_id = Uuid::now_v7();
        Self {
            inner: Arc::new(AgentUiInner {
                boot_id,
                actions: std::sync::Mutex::new(Actions::new(boot_id)),
                desktop: Mutex::new(()),
                observe,
                computer,
                browser,
                browser_context,
                egress,
                allowed_uid,
                observe_slot: Arc::new(Semaphore::new(1)),
                producers: ProducerTracker {
                    active: AtomicUsize::new(0),
                    idle: Notify::new(),
                },
            }),
        }
    }

    fn actions(&self) -> std::sync::MutexGuard<'_, Actions> {
        self.inner
            .actions
            .lock()
            .expect("action registry lock poisoned")
    }

    #[cfg(test)]
    pub(crate) fn boot_id(&self) -> Uuid {
        self.inner.boot_id
    }

    #[cfg(test)]
    pub(crate) fn egress(&self) -> &EgressProxy {
        &self.inner.egress
    }

    pub fn has_default_browser_context(&self) -> bool {
        self.inner.browser_context.is_some()
    }

    pub async fn release_held_keys(&self) -> Result<(), ToolError> {
        self.inner.browser.release_held_keys().await
    }

    pub fn lookup(&self, action_id: Uuid) -> ReceiptLookup {
        self.actions().lookup(action_id)
    }

    pub fn cancel(&self, action_id: Uuid) -> Result<Cancellation, crate::actions::RegistryError> {
        self.actions().cancel(action_id)
    }

    pub async fn install_policy(
        &self,
        version: String,
        policy: NetworkPolicy,
    ) -> Result<String, PolicyInstallError> {
        let _desktop = self.inner.desktop.lock().await;
        self.inner.egress.install(version, policy).await
    }

    pub async fn execute_computer(
        &self,
        request: ComputerActionRequest,
        shutdown: &CancellationToken,
    ) -> Result<ComputerActionResponse, ToolError> {
        self.execute_write(request.action_id, request.boot_id, shutdown, |cancel| {
            let computer = Arc::clone(&self.inner.computer);
            async move { computer.execute(request, cancel).await }
        })
        .await
    }

    pub async fn execute_browser(
        &self,
        request: BrowserActionRequest,
        shutdown: &CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        self.execute_write(request.action_id, request.boot_id, shutdown, |cancel| {
            let browser = Arc::clone(&self.inner.browser);
            async move { browser.execute(request, cancel).await }
        })
        .await
    }

    async fn execute_write<T, F, Fut>(
        &self,
        action_id: Uuid,
        boot_id: Uuid,
        shutdown: &CancellationToken,
        run: F,
    ) -> Result<T, ToolError>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: std::future::Future<Output = Result<T, ToolError>>,
    {
        if boot_id != self.inner.boot_id {
            return Err(crate::error(
                ToolErrorCode::StaleFrame,
                "boot_id does not match",
            ));
        }

        // Actions admits one running write. A concurrent Computer/Browser
        // request waits here instead of overlapping the backend; lookup and
        // cancel stay on the actions lock and never take the desktop lock.
        let (cancel, _rx) = loop {
            let admission = self.actions().start(action_id, shutdown);
            match admission {
                Ok(Admission::Started(cancel, rx)) => break (cancel, rx),
                Ok(Admission::Finished(receipt))
                    if receipt.boot_id == self.inner.boot_id && receipt.action_id == action_id =>
                {
                    return Err(crate::error(
                        ToolErrorCode::IdempotencyConflict,
                        "action already finished",
                    ));
                }
                Ok(Admission::Finished(_)) => {
                    return Err(crate::error(
                        ToolErrorCode::IdempotencyConflict,
                        "action already finished",
                    ));
                }
                Err(crate::actions::RegistryError::InFlight) => {
                    let _desktop = self.inner.desktop.lock().await;
                    drop(_desktop);
                    tokio::task::yield_now().await;
                }
                Err(_) => {
                    return Err(crate::error(
                        ToolErrorCode::InFlight,
                        "action registry rejected start",
                    ));
                }
            }
        };

        let outcome = async {
            let _desktop = self.inner.desktop.lock().await;
            if cancel.is_cancelled() {
                return Err(crate::error(ToolErrorCode::Cancelled, "action cancelled"));
            }
            require_synced_policy(&self.inner.egress)?;
            run(cancel.clone()).await
        }
        .await;

        let receipt_outcome = match &outcome {
            Ok(_) => Outcome::Succeeded,
            Err(error) if error.code == ToolErrorCode::Cancelled => Outcome::Cancelled,
            Err(error) if error.code == ToolErrorCode::PolicyDenied => {
                Outcome::Failed(crate::actions::FailureCode::PolicyDenied)
            }
            Err(error) if error.code == ToolErrorCode::InvalidInput => {
                Outcome::Failed(crate::actions::FailureCode::InvalidInput)
            }
            Err(error) if error.code == ToolErrorCode::StaleFrame => {
                Outcome::Failed(crate::actions::FailureCode::StaleFrame)
            }
            Err(error) if error.code == ToolErrorCode::OutcomeUnknown => Outcome::Unknown,
            Err(_) => Outcome::Failed(crate::actions::FailureCode::GuestError),
        };
        self.actions().finish(
            action_id,
            StoredReceipt::new(self.inner.boot_id, action_id, receipt_outcome),
        );
        outcome
    }

    #[cfg(test)]
    pub(crate) async fn replace_frame(&self, frame: crate::computer::RawFrame) {
        match &self.inner.observe {
            ObserveBackend::Synthetic(source) => {
                *source.frame.lock().await = frame;
            }
            ObserveBackend::X11(_) => {
                panic!("replace_frame is only available for synthetic ObserveUi tests")
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_producers(&self) {
        loop {
            let notified = self.inner.producers.idle.notified();
            if self.inner.producers.active.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
fn local_egress() -> EgressProxy {
    EgressProxy::new("").expect("empty test loopback origins are valid")
}

#[cfg(test)]
#[async_trait::async_trait]
impl ComputerBackend for UnavailableComputer {
    fn ready(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        _request: ComputerActionRequest,
        _cancel: CancellationToken,
    ) -> Result<ComputerActionResponse, ToolError> {
        Err(crate::error(
            ToolErrorCode::SandboxUnavailable,
            "computer backend is unavailable",
        ))
    }
}

#[cfg(test)]
#[async_trait::async_trait]
impl BrowserBackend for UnavailableBrowser {
    async fn health(&self) -> Result<(), ToolError> {
        Err(crate::error(
            ToolErrorCode::SandboxUnavailable,
            "browser backend is unavailable",
        ))
    }

    async fn execute(
        &self,
        _request: BrowserActionRequest,
        _cancel: CancellationToken,
    ) -> Result<BrowserActionResponse, ToolError> {
        Err(crate::error(
            ToolErrorCode::SandboxUnavailable,
            "browser backend is unavailable",
        ))
    }

    async fn release_held_keys(&self) -> Result<(), ToolError> {
        Ok(())
    }
}

impl ObserveBackend {
    async fn capture(&self) -> Result<CapturedObserve, ToolError> {
        match self {
            #[cfg(test)]
            Self::Synthetic(source) => source.capture().await,
            Self::X11(backend) => backend.capture_observe().await,
        }
    }
}

#[cfg(test)]
impl SyntheticDesktop {
    async fn capture(&self) -> Result<CapturedObserve, ToolError> {
        let frame = self.frame.lock().await.clone();
        let frame_id = self
            .history
            .lock()
            .await
            .insert(crate::computer::Snapshot::new(frame.clone()));
        Ok(CapturedObserve { frame_id, frame })
    }
}

impl ProducerGuard {
    fn begin(inner: Arc<AgentUiInner>, permit: OwnedSemaphorePermit) -> Self {
        inner.producers.active.fetch_add(1, Ordering::SeqCst);
        Self {
            tracker: inner,
            _permit: permit,
        }
    }
}

impl Drop for ProducerGuard {
    fn drop(&mut self) {
        if self.tracker.producers.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.tracker.producers.idle.notify_waiters();
        }
    }
}

impl AgentUiInner {
    fn authorize<T>(&self, request: &Request<T>) -> Result<(), Status> {
        let uid = request
            .extensions()
            .get::<tonic::transport::server::UdsConnectInfo>()
            .and_then(|info| info.peer_cred)
            .map(|cred| cred.uid())
            .ok_or_else(|| Status::unauthenticated("UDS peer credentials missing"))?;
        if uid != self.allowed_uid {
            return Err(Status::permission_denied("UDS peer UID is not allowed"));
        }
        Ok(())
    }
}

fn status_from_tool(error: ToolError) -> Status {
    match error.code {
        ToolErrorCode::InvalidInput => Status::invalid_argument(error.message),
        ToolErrorCode::QuotaExceeded => Status::resource_exhausted(error.message),
        ToolErrorCode::SandboxUnavailable => Status::unavailable(error.message),
        ToolErrorCode::Cancelled => Status::cancelled(error.message),
        ToolErrorCode::Timeout => Status::deadline_exceeded(error.message),
        ToolErrorCode::StaleFrame
        | ToolErrorCode::IdempotencyConflict
        | ToolErrorCode::InFlight
        | ToolErrorCode::OutcomeUnknown
        | ToolErrorCode::SessionExpired
        | ToolErrorCode::PolicyDenied
        | ToolErrorCode::GuestError => Status::internal(error.message),
    }
}

#[tonic::async_trait]
impl DesktopUi for AgentUiService {
    type ObserveUiStream = ReceiverStream<Result<ObserveUiPart, Status>>;

    async fn observe_ui(
        &self,
        request: Request<ObserveUiRequest>,
    ) -> Result<Response<Self::ObserveUiStream>, Status> {
        self.inner.authorize(&request)?;
        let request = request.into_inner();
        if request.source != UiSource::Computer as i32 {
            return Err(Status::invalid_argument(
                "ObserveUi currently serves the computer source",
            ));
        }
        let limit = if request.max_bytes == 0 {
            DEFAULT_MAX_BYTES
        } else {
            request.max_bytes as usize
        };

        let permit = self
            .inner
            .observe_slot
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Status::unavailable("observe slot closed"))?;

        let (header, png) = {
            let _desktop = self.inner.desktop.lock().await;
            let captured = self
                .inner
                .observe
                .capture()
                .await
                .map_err(status_from_tool)?;
            let frame_id = captured.frame_id;
            let width = captured.frame.width;
            let height = captured.frame.height;
            let frame = captured.frame;
            let png = tokio::task::spawn_blocking(move || frame.encode_png(limit))
                .await
                .map_err(|_| Status::internal("PNG encoder task failed"))?
                .map_err(status_from_tool)?;
            let header = UiFrameHeader {
                frame_id: frame_id.to_string(),
                width,
                height,
                total_bytes: u32::try_from(png.len())
                    .map_err(|_| Status::internal("PNG length does not fit in u32"))?,
                sha256: Sha256::digest(&png).to_vec(),
                desktop_generation: request.desktop_generation,
            };
            (header, png)
        };

        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let guard = ProducerGuard::begin(Arc::clone(&self.inner), permit);
        tokio::spawn(async move {
            let _guard = guard;
            if tx
                .send(Ok(ObserveUiPart {
                    part: Some(observe_ui_part::Part::Header(header)),
                }))
                .await
                .is_err()
            {
                return;
            }
            let mut offset = 0usize;
            while offset < png.len() {
                let end = offset.saturating_add(CHUNK_BYTES).min(png.len());
                let Some(bytes) = png.get(offset..end) else {
                    return;
                };
                let Ok(offset_u32) = u32::try_from(offset) else {
                    return;
                };
                if tx
                    .send(Ok(ObserveUiPart {
                        part: Some(observe_ui_part::Part::Chunk(UiFrameChunk {
                            offset: offset_u32,
                            data: bytes.to_vec().into(),
                        })),
                    }))
                    .await
                    .is_err()
                {
                    return;
                }
                if ui_frame::advance(
                    offset_u32,
                    u32::try_from(png.len()).unwrap_or(u32::MAX),
                    offset_u32,
                    bytes.len(),
                )
                .is_none()
                {
                    return;
                }
                offset = end;
            }
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn get_ui_status(
        &self,
        request: Request<GetUiStatusRequest>,
    ) -> Result<Response<GetUiStatusResponse>, Status> {
        self.inner.authorize(&request)?;
        Ok(Response::new(GetUiStatusResponse {
            boot_id: 0,
            desktop_generation: 12,
            policy_version: 0,
            ready: true,
            boot_uuid: self.inner.boot_id.to_string(),
            policy_version_id: self.inner.egress.policy_version().unwrap_or_default(),
        }))
    }
}

pub(crate) async fn serve_unix(
    listener: UnixListener,
    service: AgentUiService,
    shutdown: CancellationToken,
) -> Result<(), tonic::transport::Error> {
    tonic::transport::Server::builder()
        .add_service(DesktopUiServer::new(service))
        .serve_with_incoming_shutdown(
            UnixListenerStream::new(listener),
            shutdown.cancelled_owned(),
        )
        .await
}

#[cfg(test)]
mod tests;
