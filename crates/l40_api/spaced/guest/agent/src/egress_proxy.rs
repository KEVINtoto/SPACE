mod policy;

use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri, header};
use http_body_util::{BodyExt, Empty, Full};
use hyper::{
    body::Incoming,
    service::service_fn,
    upgrade::{self, OnUpgrade},
};
use hyper_util::rt::{TokioIo, TokioTimer};
use pplx_space_net_common::{EgressPolicyV1, NetworkPolicy};
use pplx_space_spaced_guest_ui_model::{BrowserPolicy, ToolError, ToolErrorCode};
use tokio::{
    io::{AsyncRead, AsyncWrite, copy_bidirectional},
    net::{TcpListener, TcpStream, lookup_host},
    sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_util::{bytes, sync::CancellationToken, task::TaskTracker};
use url::Host;

use self::policy::{
    Origin, allowed, may_resolve, parse_header_name, parse_test_origins, valid_upgrade,
};

const MAX_CONNECTIONS: usize = 128;
const MAX_DNS_ADDRESSES: usize = 64;
const NETWORK_SETUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct EgressProxy(Arc<Inner>);

struct Inner {
    state: Mutex<ProxyState>,
    update: AsyncMutex<()>,
    loopback_origins: HashSet<Origin>,
    sequence: AtomicU64,
}

#[derive(Default)]
struct ProxyState {
    policy: Option<InstalledPolicy>,
    connections: HashMap<u64, ActiveConnection>,
}

struct InstalledPolicy {
    version: String,
    policy: NetworkPolicy,
}

struct ActiveConnection {
    origin: Origin,
    addresses: Vec<SocketAddr>,
    revoked: CancellationToken,
    closed: CancellationToken,
}

struct ConnectionScope {
    proxy: EgressProxy,
    id: u64,
    revoked: CancellationToken,
    closed: CancellationToken,
    tasks: TaskTracker,
    _slot: OwnedSemaphorePermit,
}

impl Drop for ConnectionScope {
    fn drop(&mut self) {
        // All I/O tasks own a scope. The final owner drops its sockets
        // before releasing the revocation acknowledgement.
        self.proxy.state().connections.remove(&self.id);
        self.closed.cancel();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProxyConfigError {
    #[error("test loopback origins must be exact HTTP(S) loopback origins")]
    InvalidTestOrigin,
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyInstallError {
    #[error("invalid browser egress policy version or rules")]
    Invalid,
    #[error("policy version is already bound to different rules")]
    VersionConflict,
}

impl EgressProxy {
    pub fn new(test_loopback_origins: &str) -> Result<Self, ProxyConfigError> {
        let loopback_origins = parse_test_origins(test_loopback_origins)
            .ok_or(ProxyConfigError::InvalidTestOrigin)?
            .into_iter()
            .collect();
        Ok(Self(Arc::new(Inner {
            state: Mutex::new(ProxyState::default()),
            update: AsyncMutex::new(()),
            loopback_origins,
            sequence: AtomicU64::new(0),
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ProxyState> {
        self.0.state.lock().expect("egress policy lock poisoned")
    }

    pub fn policy_version(&self) -> Option<String> {
        self.state()
            .policy
            .as_ref()
            .map(|policy| policy.version.clone())
    }

    pub async fn install(
        &self,
        version: String,
        policy: NetworkPolicy,
    ) -> Result<String, PolicyInstallError> {
        if version.is_empty()
            || version.len() > 128
            || !version.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            })
        {
            return Err(PolicyInstallError::Invalid);
        }

        let update = self.0.update.lock().await;
        let closing = {
            let mut state = self.state();
            if state
                .policy
                .as_ref()
                .is_some_and(|current| current.version == version && current.policy != policy)
            {
                return Err(PolicyInstallError::VersionConflict);
            }
            let closing = state
                .connections
                .values()
                .filter(|conn| !self.permits(&policy.egress, &conn.origin, &conn.addresses))
                .map(|conn| {
                    conn.revoked.cancel();
                    conn.closed.clone()
                })
                .collect::<Vec<_>>();
            state.policy = Some(InstalledPolicy {
                version: version.clone(),
                policy,
            });
            closing
        };
        for closed in closing {
            closed.cancelled().await;
        }
        Ok(version)
    }

    fn permits(&self, policy: &EgressPolicyV1, origin: &Origin, addresses: &[SocketAddr]) -> bool {
        !addresses.is_empty()
            && allowed(
                policy,
                origin,
                addresses.iter().map(SocketAddr::ip),
                self.0.loopback_origins.contains(origin),
            )
    }

    fn permits_resolution(&self, origin: &Origin) -> bool {
        self.state().policy.as_ref().is_some_and(|policy| {
            may_resolve(
                &policy.policy.egress,
                origin,
                self.0.loopback_origins.contains(origin),
            )
        })
    }

    fn register(
        &self,
        scope: &ConnectionScope,
        origin: Origin,
        addresses: Vec<SocketAddr>,
    ) -> bool {
        let mut state = self.state();
        if !state
            .policy
            .as_ref()
            .is_some_and(|policy| self.permits(&policy.policy.egress, &origin, &addresses))
        {
            return false;
        }
        state.connections.insert(
            scope.id,
            ActiveConnection {
                origin,
                addresses,
                revoked: scope.revoked.clone(),
                closed: scope.closed.clone(),
            },
        );
        true
    }

    pub async fn serve(
        &self,
        listener: TcpListener,
        shutdown: CancellationToken,
    ) -> io::Result<()> {
        if !listener.local_addr()?.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "egress proxy must bind loopback",
            ));
        }
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let tasks = TaskTracker::new();
        let result = loop {
            let slot = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break Ok(()),
                slot = slots.clone().acquire_owned() => slot.expect("connection limiter open"),
            };
            let accepted = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break Ok(()),
                accepted = listener.accept() => accepted,
            };
            let socket = match accepted {
                Ok((socket, _)) => socket,
                Err(error) => break Err(error),
            };
            let scope = Arc::new(ConnectionScope {
                proxy: self.clone(),
                id: self.0.sequence.fetch_add(1, Ordering::Relaxed),
                revoked: shutdown.child_token(),
                closed: CancellationToken::new(),
                tasks: tasks.clone(),
                _slot: slot,
            });
            tasks.spawn(serve_connection(socket, scope));
        };
        shutdown.cancel();
        tasks.close();
        tasks.wait().await;
        result
    }

    pub fn writes_allowed(&self) -> bool {
        self.policy_version().is_some()
    }
}

pub const CHROMIUM_PROXY_ADDR: &str = "127.0.0.1:893";

pub async fn bind_chromium_proxy() -> io::Result<TcpListener> {
    let listener = TcpListener::bind(CHROMIUM_PROXY_ADDR).await?;
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "egress proxy must bind loopback",
        ));
    }
    Ok(listener)
}

pub(crate) fn require_synced_policy(proxy: &EgressProxy) -> Result<(), ToolError> {
    if proxy.writes_allowed() {
        Ok(())
    } else {
        Err(crate::error(
            ToolErrorCode::PolicyDenied,
            "egress policy is not provisioned",
        ))
    }
}

async fn serve_connection(socket: TcpStream, scope: Arc<ConnectionScope>) {
    let handler_scope = scope.clone();
    let handler = service_fn(move |request| {
        let handler_scope = handler_scope.clone();
        async move { Ok::<_, std::convert::Infallible>(proxy_request(request, handler_scope).await) }
    });
    // A connection can be revoked atomically because it carries one origin.
    let mut http = hyper::server::conn::http1::Builder::new();
    http.keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(NETWORK_SETUP_TIMEOUT);
    let connection = http
        .serve_connection(TokioIo::new(socket), handler)
        .with_upgrades();
    tokio::select! {
        biased;
        _ = scope.revoked.cancelled() => {},
        _ = connection => {},
    }
}

async fn proxy_request(
    mut request: Request<Incoming>,
    scope: Arc<ConnectionScope>,
) -> Response<ProxyBody> {
    let Some(origin) = Origin::request(request.method(), request.uri()) else {
        return empty(StatusCode::BAD_REQUEST);
    };
    // Apply rules that do not depend on resolved addresses before spending a
    // DNS lookup. Registration later rechecks against the latest policy.
    if !scope.proxy.permits_resolution(&origin) {
        return empty(StatusCode::FORBIDDEN);
    }
    let addresses = match timeout(NETWORK_SETUP_TIMEOUT, resolve(&origin)).await {
        Ok(Ok(addresses)) if (1..=MAX_DNS_ADDRESSES).contains(&addresses.len()) => addresses,
        _ => return empty(StatusCode::BAD_GATEWAY),
    };
    if !scope
        .proxy
        .register(&scope, origin.clone(), addresses.clone())
    {
        return empty(StatusCode::FORBIDDEN);
    }
    let upstream = match timeout(
        NETWORK_SETUP_TIMEOUT,
        TcpStream::connect(addresses.as_slice()),
    )
    .await
    {
        Ok(Ok(upstream)) => upstream,
        _ => return empty(StatusCode::BAD_GATEWAY),
    };
    if request.method() == Method::CONNECT {
        let downstream = upgrade::on(&mut request);
        let tasks = scope.tasks.clone();
        tasks.spawn(async move {
            tunnel(&scope, async {
                Ok((TokioIo::new(downstream.await?), upstream))
            })
            .await;
        });
        return empty(StatusCode::OK);
    }
    forward_http(request, origin, upstream, scope).await
}

async fn resolve(origin: &Origin) -> io::Result<Vec<SocketAddr>> {
    match &origin.host {
        Host::Ipv4(address) => Ok(vec![SocketAddr::new((*address).into(), origin.port)]),
        Host::Ipv6(address) => Ok(vec![SocketAddr::new((*address).into(), origin.port)]),
        Host::Domain(domain) => Ok(lookup_host((domain.as_str(), origin.port))
            .await?
            .take(MAX_DNS_ADDRESSES + 1)
            .collect()),
    }
}

async fn forward_http(
    mut request: Request<Incoming>,
    origin: Origin,
    upstream: TcpStream,
    scope: Arc<ConnectionScope>,
) -> Response<ProxyBody> {
    let wants_upgrade = websocket_upgrade(request.headers());
    let downstream_upgrade = wants_upgrade.then(|| upgrade::on(&mut request));
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let Ok(target) = target.parse::<Uri>() else {
        return empty(StatusCode::BAD_REQUEST);
    };
    let Ok(host) = HeaderValue::from_str(&origin.authority()) else {
        return empty(StatusCode::BAD_REQUEST);
    };
    *request.uri_mut() = target;
    strip_hop_headers(request.headers_mut(), wants_upgrade);
    request.headers_mut().insert(header::HOST, host);
    let Ok((mut sender, connection)) =
        hyper::client::conn::http1::handshake(TokioIo::new(upstream)).await
    else {
        return empty(StatusCode::BAD_GATEWAY);
    };
    let driver_scope = scope.clone();
    let upstream_abort = scope.revoked.child_token();
    let upstream_abort_driver = upstream_abort.clone();
    scope.tasks.spawn(async move {
        let _scope = driver_scope;
        let connection = connection.with_upgrades();
        tokio::select! {
            biased;
            _ = upstream_abort_driver.cancelled() => {},
            _ = connection => {},
        }
    });
    // Bound an origin that accepts the dial but never sends its response
    // headers. The body may still stream while its lived policy allows it.
    let mut response = match timeout(NETWORK_SETUP_TIMEOUT, sender.send_request(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => {
            upstream_abort.cancel();
            return empty(StatusCode::BAD_GATEWAY);
        }
        Err(_) => {
            upstream_abort.cancel();
            return empty(StatusCode::GATEWAY_TIMEOUT);
        }
    };
    let upgraded = response.status() == StatusCode::SWITCHING_PROTOCOLS;
    if upgraded {
        let Some(downstream) = downstream_upgrade.filter(|_| websocket_upgrade(response.headers()))
        else {
            return empty(StatusCode::BAD_GATEWAY);
        };
        let upstream = upgrade::on(&mut response);
        let tasks = scope.tasks.clone();
        tasks.spawn(async move {
            tunnel(&scope, async { upgrade_pair(downstream, upstream).await }).await;
        });
    }
    strip_hop_headers(response.headers_mut(), upgraded);
    response.map(ProxyBody::new)
}

fn websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|value| valid_upgrade(value.as_bytes()))
        && connection_headers(headers).any(|name| name == header::UPGRADE)
}

fn connection_headers(headers: &HeaderMap) -> impl Iterator<Item = http::HeaderName> + '_ {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(parse_header_name)
}

fn strip_hop_headers(headers: &mut HeaderMap, websocket: bool) {
    let named = connection_headers(headers).collect::<Vec<_>>();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
    if websocket {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    }
}

async fn upgrade_pair(
    downstream: OnUpgrade,
    upstream: OnUpgrade,
) -> Result<(TokioIo<upgrade::Upgraded>, TokioIo<upgrade::Upgraded>), hyper::Error> {
    let (downstream, upstream) = tokio::try_join!(downstream, upstream)?;
    Ok((TokioIo::new(downstream), TokioIo::new(upstream)))
}

async fn tunnel<A, B>(
    scope: &ConnectionScope,
    connected: impl Future<Output = Result<(A, B), hyper::Error>>,
) where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    tokio::select! {
        biased;
        _ = scope.revoked.cancelled() => {},
        _ = async {
            if let Ok((mut downstream, mut upstream)) = connected.await {
                let _ = copy_bidirectional(&mut downstream, &mut upstream).await;
            }
        } => {},
    }
}

type ProxyBody = http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>;

fn empty(status: StatusCode) -> Response<ProxyBody> {
    let mut response = Response::new(Empty::new().map_err(|never| match never {}).boxed());
    *response.status_mut() = status;
    response
}

#[cfg(test)]
#[path = "egress_proxy/tests.rs"]
mod tests;
