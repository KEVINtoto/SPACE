mod clipboard;
mod input;

use std::{
    fs,
    io::{self, Read},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;

use pplx_space_spaced_guest_ui_model::{
    ActiveWindow, ComputerActionRequest, ComputerActionResponse, FrameBounds, ToolError,
    ToolErrorCode,
};
use tokio::{sync::oneshot, time::timeout};
use tokio_util::sync::CancellationToken;
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{AtomEnum, ConnectionExt, ImageFormat, ImageOrder, VisualClass, Window},
        xtest::ConnectionExt as _,
    },
    rust_connection::{DefaultStream, RustConnection},
};

use super::{
    CapturedObserve, ComputerBackend,
    capture::Operation,
    frame::{History, RawFrame, Snapshot},
};
use crate::{
    egress_proxy::{EgressProxy, require_synced_policy},
    error, guest_error,
};

const PUMP_INTERVAL: Duration = Duration::from_millis(10);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(4);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PIXELS: u32 = 4096 * 2160;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_WM_NAME,
        UTF8_STRING,
        CLIPBOARD,
        TARGETS,
        TEXT,
        INCR,
        AGENT_COMPUTER_CLIPBOARD,
    }
}

pub struct X11Backend {
    jobs: SyncSender<Job>,
    ready: Arc<AtomicBool>,
    shutdown: CancellationToken,
    stopped: CancellationToken,
    egress: EgressProxy,
}

enum Job {
    Execute {
        request: ComputerActionRequest,
        cancel: CancellationToken,
        deadline: Instant,
        reply: oneshot::Sender<Result<ComputerActionResponse, ToolError>>,
    },
    Capture {
        cancel: CancellationToken,
        deadline: Instant,
        reply: oneshot::Sender<Result<CapturedObserve, ToolError>>,
    },
}

impl X11Backend {
    #[cfg(test)]
    pub fn spawn(
        display: String,
        authority: PathBuf,
        epoch: u64,
        shutdown: CancellationToken,
    ) -> io::Result<Self> {
        let egress = EgressProxy::new("")
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        Self::spawn_with_egress(display, authority, epoch, shutdown, egress)
    }

    pub fn spawn_with_egress(
        display: String,
        authority: PathBuf,
        epoch: u64,
        shutdown: CancellationToken,
        egress: EgressProxy,
    ) -> io::Result<Self> {
        let display = LocalDisplay::parse(&display)?;
        let (jobs, rx) = mpsc::sync_channel(1);
        let stopped = CancellationToken::new();
        let worker_stopped = stopped.clone();
        let worker_shutdown = shutdown.clone();
        let ready = Arc::new(AtomicBool::new(false));
        let worker_ready = ready.clone();
        thread::Builder::new()
            .name("agent-x11".into())
            .spawn(move || {
                let _stopped = worker_stopped.drop_guard();
                let _stop_daemon = worker_shutdown.clone().drop_guard();
                let mut desktop = loop {
                    if worker_shutdown.is_cancelled() {
                        return;
                    }
                    if let Ok(desktop) = Desktop::connect(&display, &authority) {
                        break desktop;
                    }
                    thread::sleep(Duration::from_millis(250));
                };
                if desktop.release_inherited_input().is_err() {
                    return;
                }
                worker_ready.store(true, Ordering::Release);
                desktop.serve(rx, History::new(epoch), &worker_shutdown);
                worker_ready.store(false, Ordering::Release);
                let _ = desktop.release_all_held_keys();
            })?;
        Ok(Self {
            jobs,
            ready,
            shutdown,
            stopped,
            egress,
        })
    }

    #[cfg(test)]
    pub(crate) fn egress(&self) -> &EgressProxy {
        &self.egress
    }

    pub async fn wait_stopped(&self) {
        self.stopped.cancelled().await;
    }

    /// Capture one raw desktop frame and record it in the worker history.
    pub(crate) async fn capture_observe(&self) -> Result<CapturedObserve, ToolError> {
        if !self.ready() {
            return Err(error(
                ToolErrorCode::SandboxUnavailable,
                "X11 worker is unavailable",
            ));
        }
        let cancel = CancellationToken::new();
        let (reply, mut result) = oneshot::channel();
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        self.jobs
            .try_send(Job::Capture {
                cancel: cancel.clone(),
                deadline,
                reply,
            })
            .map_err(|_| {
                error(
                    ToolErrorCode::SandboxUnavailable,
                    "X11 worker is unavailable",
                )
            })?;
        tokio::select! {
            biased;
            result = &mut result => {
                return result.map_err(|_| {
                    error(
                        ToolErrorCode::SandboxUnavailable,
                        "X11 worker is unavailable",
                    )
                })?;
            }
            () = cancel.cancelled() => {}
            () = tokio::time::sleep_until(deadline.into()) => cancel.cancel(),
        }
        match timeout(CLEANUP_TIMEOUT, result).await {
            Ok(Ok(result)) => result,
            _ => Err(error(
                ToolErrorCode::Timeout,
                "X11 capture exceeded its deadline",
            )),
        }
    }
}

#[async_trait::async_trait]
impl ComputerBackend for X11Backend {
    fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    async fn execute(
        &self,
        request: ComputerActionRequest,
        cancel: CancellationToken,
    ) -> Result<ComputerActionResponse, ToolError> {
        require_synced_policy(&self.egress)?;
        let (reply, mut result) = oneshot::channel();
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
        self.jobs
            .try_send(Job::Execute {
                request,
                cancel: cancel.clone(),
                deadline,
                reply,
            })
            .map_err(|_| {
                error(
                    ToolErrorCode::SandboxUnavailable,
                    "X11 worker is unavailable",
                )
            })?;
        tokio::select! {
            biased;
            result = &mut result => return result.map_err(|_| uncertain())?,
            () = cancel.cancelled() => {},
            () = tokio::time::sleep_until(deadline.into()) => cancel.cancel(),
        }
        match timeout(CLEANUP_TIMEOUT, result).await {
            Ok(Ok(result)) => result,
            _ => {
                self.shutdown.cancel();
                Err(uncertain())
            }
        }
    }
}

fn uncertain() -> ToolError {
    error(
        ToolErrorCode::OutcomeUnknown,
        "X11 input cleanup could not be confirmed",
    )
}

pub(crate) struct Desktop {
    conn: RustConnection,
    screen: usize,
    root: Window,
    atoms: Atoms,
    clipboard: clipboard::Clipboard,
    held: input::Held,
}

struct LocalDisplay {
    number: u16,
    screen: usize,
}

impl LocalDisplay {
    fn parse(display: &str) -> io::Result<Self> {
        let local = display
            .strip_prefix(':')
            .ok_or(io::ErrorKind::InvalidInput)?;
        let (number, screen) = local.split_once('.').unwrap_or((local, "0"));
        Ok(Self {
            number: number.parse().map_err(|_| io::ErrorKind::InvalidInput)?,
            screen: screen.parse().map_err(|_| io::ErrorKind::InvalidInput)?,
        })
    }

    fn connect(&self) -> io::Result<UnixStream> {
        let path = format!("/tmp/.X11-unix/X{}", self.number);
        let socket = UnixStream::connect(&path);
        #[cfg(target_os = "linux")]
        let socket = socket.or_else(|_| {
            use std::os::linux::net::SocketAddrExt;

            let abstract_address =
                std::os::unix::net::SocketAddr::from_abstract_name(path.as_bytes())?;
            UnixStream::connect_addr(&abstract_address)
        });
        socket
    }
}

impl Desktop {
    fn connect(display: &LocalDisplay, authority: &Path) -> Result<Self, ToolError> {
        let socket = display.connect().map_err(guest_error)?;
        let file = fs::File::open(authority).map_err(guest_error)?;
        #[cfg(target_os = "linux")]
        if rustix::net::sockopt::socket_peercred(&socket)
            .map_err(guest_error)?
            .uid
            .as_raw()
            != file.metadata().map_err(guest_error)?.uid()
        {
            return Err(guest_error(
                "X11 listener UID differs from the Xauthority owner",
            ));
        }
        let (stream, (_, host)) = DefaultStream::from_unix_stream(socket).map_err(guest_error)?;
        let cookie = auth_cookie(file, &host, display.number).map_err(guest_error)?;
        let screen = display.screen;
        let conn = RustConnection::connect_to_stream_with_auth_info(
            stream,
            screen,
            b"MIT-MAGIC-COOKIE-1".to_vec(),
            cookie,
        )
        .map_err(guest_error)?;
        conn.xtest_get_version(2, 2)
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| guest_error("X11 screen is unavailable"))?
            .root;
        let atoms = Atoms::new(&conn)
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?;
        let clipboard = clipboard::Clipboard::new(&conn, root)?;
        Ok(Self {
            conn,
            screen,
            root,
            atoms,
            clipboard,
            held: input::Held::default(),
        })
    }

    fn serve(&mut self, jobs: Receiver<Job>, mut history: History, shutdown: &CancellationToken) {
        while !shutdown.is_cancelled() {
            match jobs.recv_timeout(PUMP_INTERVAL) {
                Ok(Job::Execute {
                    request,
                    cancel,
                    deadline,
                    reply,
                }) => {
                    let result =
                        Operation::new(&request, cancel.clone(), deadline).run(self, &mut history);
                    let needs_cleanup = result
                        .as_ref()
                        .is_err_and(|error| error.code != ToolErrorCode::StaleFrame)
                        || cancel.is_cancelled();
                    let stopped = needs_cleanup && self.release_all_held_keys().is_err();
                    let _ = reply.send(if stopped { Err(uncertain()) } else { result });
                    if stopped {
                        break;
                    }
                }
                Ok(Job::Capture {
                    cancel,
                    deadline,
                    reply,
                }) => {
                    let result = if cancel.is_cancelled() {
                        Err(error(ToolErrorCode::Cancelled, "X11 capture was cancelled"))
                    } else if Instant::now() >= deadline {
                        Err(error(
                            ToolErrorCode::Timeout,
                            "X11 capture exceeded its deadline",
                        ))
                    } else {
                        self.capture_raw().map(|frame| {
                            let frame_id = history.insert(Snapshot::new(frame.clone()));
                            CapturedObserve { frame_id, frame }
                        })
                    };
                    let _ = reply.send(result);
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if self.pump_events().is_err() {
                        break;
                    }
                }
            }
        }
    }

    pub(crate) fn screen_size(&self) -> Result<(u32, u32), ToolError> {
        let geometry = self
            .conn
            .get_geometry(self.root)
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?;
        Ok((geometry.width.into(), geometry.height.into()))
    }

    pub(crate) fn capture_raw(&self) -> Result<RawFrame, ToolError> {
        let (width, height) = self.screen_size()?;
        if width == 0 || height == 0 || width * height > MAX_PIXELS {
            return Err(error(
                ToolErrorCode::QuotaExceeded,
                "X11 screen exceeds the pixel limit",
            ));
        }
        let image = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                0,
                0,
                width as u16,
                height as u16,
                u32::MAX,
            )
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?;
        let setup = self.conn.setup();
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == image.depth)
            .ok_or_else(|| guest_error("unknown X11 pixel format"))?;
        let visual = setup
            .roots
            .get(self.screen)
            .ok_or_else(|| guest_error("X11 screen is unavailable"))?
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| {
                visual.visual_id == image.visual && visual.class == VisualClass::TRUE_COLOR
            })
            .ok_or_else(|| guest_error("X11 screen needs a TrueColor visual"))?;
        let bytes = usize::from(format.bits_per_pixel) / 8;
        let pad = u32::from(format.scanline_pad);
        if !(2..=4).contains(&bytes) || pad == 0 {
            return Err(guest_error("unsupported X11 pixel packing"));
        }
        let stride = ((width * u32::from(format.bits_per_pixel)).div_ceil(pad) * pad / 8) as usize;
        if stride * height as usize > image.data.len() {
            return Err(guest_error("truncated X11 screenshot"));
        }
        let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
        if masks.contains(&0) {
            return Err(guest_error("empty X11 channel mask"));
        }
        let channels =
            masks.map(|mask| (mask, mask.trailing_zeros(), mask >> mask.trailing_zeros()));
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for row in image.data.chunks_exact(stride).take(height as usize) {
            for pixel in row.chunks_exact(bytes).take(width as usize) {
                let mut value = [0; 4];
                let value = if setup.image_byte_order == ImageOrder::LSB_FIRST {
                    value
                        .get_mut(..bytes)
                        .ok_or_else(|| guest_error("unsupported X11 pixel packing"))?
                        .copy_from_slice(pixel);
                    u32::from_le_bytes(value)
                } else {
                    value
                        .get_mut(4 - bytes..)
                        .ok_or_else(|| guest_error("unsupported X11 pixel packing"))?
                        .copy_from_slice(pixel);
                    u32::from_be_bytes(value)
                };
                rgb.extend(channels.map(|(mask, shift, max)| {
                    (u64::from((value & mask) >> shift) * 255 / u64::from(max)) as u8
                }));
            }
        }
        Ok(RawFrame {
            width,
            height,
            rgb,
            active: self.active_window(),
        })
    }

    fn active_window(&self) -> Option<ActiveWindow> {
        let id = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms._NET_ACTIVE_WINDOW,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()?
            .reply()
            .ok()?
            .value32()
            .and_then(|mut ids| ids.next())
            .filter(|id| *id > 1)
            .or_else(|| {
                self.conn
                    .get_input_focus()
                    .ok()?
                    .reply()
                    .ok()
                    .map(|focus| focus.focus)
            })
            .filter(|id| *id > 1 && *id != self.root)?;
        let geometry = self.conn.get_geometry(id).ok()?.reply().ok()?;
        let position = self
            .conn
            .translate_coordinates(id, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let title = self
            .conn
            .get_property(
                false,
                id,
                self.atoms._NET_WM_NAME,
                self.atoms.UTF8_STRING,
                0,
                256,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .filter(|title| title.format == 8 && !title.value.is_empty())
            .or_else(|| {
                self.conn
                    .get_property(false, id, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
                    .ok()?
                    .reply()
                    .ok()
            })
            .map(|title| String::from_utf8_lossy(&title.value).into_owned())
            .unwrap_or_default();
        Some(ActiveWindow {
            id,
            title,
            bounds: FrameBounds {
                x: position.dst_x.into(),
                y: position.dst_y.into(),
                width: geometry.width.into(),
                height: geometry.height.into(),
            },
        })
    }
}

// Read only the credential for this local display. Xauthority records are
// big-endian, with four length-prefixed fields after the family.
fn auth_cookie(file: fs::File, host: &[u8], number: u16) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut data)?;
    let mut records = data.as_slice();
    let display = number.to_string();
    let mut wildcard = None;
    if data.len() <= 64 * 1024 {
        while let Some((record_family, rest)) = records.split_first_chunk::<2>() {
            records = rest;
            let mut fields = [&[][..]; 4];
            for field in &mut fields {
                let (length, rest) = records
                    .split_first_chunk::<2>()
                    .ok_or(io::ErrorKind::InvalidData)?;
                (*field, records) = rest
                    .split_at_checked(u16::from_be_bytes(*length).into())
                    .ok_or(io::ErrorKind::InvalidData)?;
            }
            let [address, display_number, protocol, cookie] = fields;
            if (display_number.is_empty() || display_number == display.as_bytes())
                && protocol == b"MIT-MAGIC-COOKIE-1"
                && cookie.len() == 16
            {
                match u16::from_be_bytes(*record_family) {
                    256 if address == host => return Ok(cookie.to_vec()),
                    u16::MAX => wildcard = Some(cookie.to_vec()),
                    _ => (),
                }
            }
        }
    }
    wildcard.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "no Xauthority cookie for the local display",
        )
    })
}

#[cfg(test)]
mod tests;
