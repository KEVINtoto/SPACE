use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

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
use pplx_space_spaced_guest_ui_model::{ToolError, ToolErrorCode};
use sha2::{Digest, Sha256};
use tokio::{
    net::UnixListener,
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc},
};
use tokio_stream::wrappers::{ReceiverStream, UnixListenerStream};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

use crate::computer::{CapturedObserve, History, RawFrame, Snapshot, X11Backend};

const CHUNK_BYTES: usize = 64 * 1024;
const STREAM_QUEUE: usize = 2;
const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024;
const SYNTHETIC_EPOCH: u64 = 42;

#[derive(Clone)]
pub(crate) struct AgentUiService {
    inner: Arc<AgentUiInner>,
}

struct AgentUiInner {
    backend: ObserveBackend,
    desktop: Mutex<()>,
    allowed_uid: u32,
    observe_slot: Arc<Semaphore>,
    producers: ProducerTracker,
}

enum ObserveBackend {
    Synthetic(Box<SyntheticDesktop>),
    X11(Arc<X11Backend>),
}

struct SyntheticDesktop {
    frame: Mutex<RawFrame>,
    history: Mutex<History>,
}

struct ProducerTracker {
    active: AtomicUsize,
    idle: Notify,
}

struct ProducerGuard {
    tracker: Arc<AgentUiInner>,
    _permit: OwnedSemaphorePermit,
}

impl AgentUiService {
    pub(crate) fn with_static_frame(frame: RawFrame, allowed_uid: u32) -> Self {
        Self::new(
            ObserveBackend::Synthetic(Box::new(SyntheticDesktop {
                frame: Mutex::new(frame),
                history: Mutex::new(History::new(SYNTHETIC_EPOCH)),
            })),
            allowed_uid,
        )
    }

    pub(crate) fn with_x11(backend: Arc<X11Backend>, allowed_uid: u32) -> Self {
        Self::new(ObserveBackend::X11(backend), allowed_uid)
    }

    fn new(backend: ObserveBackend, allowed_uid: u32) -> Self {
        Self {
            inner: Arc::new(AgentUiInner {
                backend,
                desktop: Mutex::new(()),
                allowed_uid,
                observe_slot: Arc::new(Semaphore::new(1)),
                producers: ProducerTracker {
                    active: AtomicUsize::new(0),
                    idle: Notify::new(),
                },
            }),
        }
    }

    #[cfg(test)]
    pub(crate) async fn replace_frame(&self, frame: RawFrame) {
        match &self.inner.backend {
            ObserveBackend::Synthetic(source) => {
                *source.frame.lock().await = frame;
            }
            ObserveBackend::X11(_) => {
                panic!("replace_frame is only available for synthetic ObserveUi tests")
            }
        }
    }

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

impl ObserveBackend {
    async fn capture(&self) -> Result<CapturedObserve, ToolError> {
        match self {
            Self::Synthetic(source) => source.capture().await,
            Self::X11(backend) => backend.capture_observe().await,
        }
    }
}

impl SyntheticDesktop {
    async fn capture(&self) -> Result<CapturedObserve, ToolError> {
        let frame = self.frame.lock().await.clone();
        let frame_id = self
            .history
            .lock()
            .await
            .insert(Snapshot::new(frame.clone()));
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
                .backend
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
