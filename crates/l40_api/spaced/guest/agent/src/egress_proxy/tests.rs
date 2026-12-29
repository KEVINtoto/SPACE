use std::net::SocketAddr;

use futures_util::FutureExt;
use pplx_space_net_common::EgressDestinationV1;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

async fn install_policy(egress_proxy: &EgressProxy, version: &str, allowed: bool) {
    let mut policy = NetworkPolicy::default();
    if allowed {
        policy.egress.allow.push(EgressDestinationV1::Ip(
            std::net::Ipv4Addr::LOCALHOST.into(),
        ));
    }
    egress_proxy
        .install(version.to_owned(), policy)
        .await
        .unwrap();
}

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

async fn proxy_for(
    origin: String,
) -> (
    EgressProxy,
    SocketAddr,
    CancellationToken,
    tokio::task::JoinHandle<io::Result<()>>,
) {
    let proxy = EgressProxy::new(&origin).unwrap();
    let listener = listener().await;
    let address = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let (p, s) = (proxy.clone(), shutdown.clone());
    let task = tokio::spawn(async move { p.serve(listener, s).await });
    (proxy, address, shutdown, task)
}

async fn header(socket: &mut TcpStream) -> String {
    let mut bytes = Vec::new();
    while bytes.len() < 4096 {
        bytes.push(
            timeout(Duration::from_secs(3), socket.read_u8())
                .await
                .unwrap()
                .unwrap(),
        );
        if bytes.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8(bytes).unwrap()
}

async fn request(address: SocketAddr, request: String) -> TcpStream {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    socket
}

#[tokio::test]
async fn connect_is_revoked_on_both_sockets_before_policy_acknowledgement() {
    let canary = listener().await;
    let target = canary.local_addr().unwrap();
    let (proxy, proxy_address, shutdown, service) = proxy_for(format!("https://{target}")).await;
    install_policy(&proxy, "one", true).await;
    let request_bytes = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    let mut browser = request(proxy_address, request_bytes.clone()).await;
    assert!(header(&mut browser).await.starts_with("HTTP/1.1 200 "));
    let (mut upstream, _) = canary.accept().await.unwrap();
    browser.write_all(b"test").await.unwrap();
    let mut received = [0; 4];
    timeout(Duration::from_secs(3), upstream.read_exact(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&received, b"test");

    timeout(Duration::from_secs(3), install_policy(&proxy, "two", false))
        .await
        .unwrap();
    for socket in [&mut browser, &mut upstream] {
        let closed = timeout(Duration::from_secs(3), socket.read_u8())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            closed.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
        ));
    }
    let mut denied = request(proxy_address, request_bytes).await;
    assert!(header(&mut denied).await.starts_with("HTTP/1.1 403 "));
    assert!(canary.accept().now_or_never().is_none());
    shutdown.cancel();
    service.await.unwrap().unwrap();
}

#[tokio::test]
async fn unsynced_proxy_denies_egress_and_reports_no_version() {
    let canary = listener().await;
    let target = canary.local_addr().unwrap();
    let (proxy, proxy_address, shutdown, service) = proxy_for(format!("http://{target}")).await;
    assert_eq!(proxy.policy_version(), None);
    assert!(!proxy.writes_allowed());
    assert_eq!(
        require_synced_policy(&proxy).unwrap_err().code,
        pplx_space_spaced_guest_ui_model::ToolErrorCode::PolicyDenied
    );

    let mut denied = request(
        proxy_address,
        format!("GET http://{target}/ HTTP/1.1\r\nHost: {target}\r\n\r\n"),
    )
    .await;
    assert!(header(&mut denied).await.starts_with("HTTP/1.1 403 "));
    assert!(canary.accept().now_or_never().is_none());

    install_policy(&proxy, "one", true).await;
    assert_eq!(proxy.policy_version().as_deref(), Some("one"));
    assert!(proxy.writes_allowed());
    require_synced_policy(&proxy).unwrap();

    shutdown.cancel();
    service.await.unwrap().unwrap();
}

#[tokio::test]
async fn serve_rejects_non_loopback_bind() {
    let proxy = EgressProxy::new("").unwrap();
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let error = proxy
        .serve(listener, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn chromium_proxy_binds_loopback_893() {
    let address: SocketAddr = CHROMIUM_PROXY_ADDR.parse().unwrap();
    assert_eq!(address, "127.0.0.1:893".parse().unwrap());
    match bind_chromium_proxy().await {
        Ok(listener) => assert_eq!(listener.local_addr().unwrap(), address),
        // Unprivileged test processes cannot bind ports below 1024. The
        // production binary receives cap_net_bind_service in a later step.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        Err(error) => panic!("bind chromium proxy: {error}"),
    }
}

#[tokio::test]
async fn http_preflight_uses_the_same_policy_and_forwards_only_to_the_exact_origin() {
    let canary = listener().await;
    let target = canary.local_addr().unwrap();
    let blocked = listener().await;
    let blocked_address = blocked.local_addr().unwrap();
    let (proxy, proxy_address, shutdown, service) = proxy_for(format!("http://{target}")).await;
    let options = format!(
        "OPTIONS http://{target}/canary HTTP/1.1\r\nHost: misleading.test\r\nProxy-Authorization: local-credential\r\nConnection: X-Hop\r\nX-Hop: hop-header\r\n\r\n"
    );
    let mut before_policy = request(proxy_address, options.clone()).await;
    assert!(
        header(&mut before_policy)
            .await
            .starts_with("HTTP/1.1 403 ")
    );
    assert!(canary.accept().now_or_never().is_none());
    install_policy(&proxy, "one", true).await;
    let mut browser = request(proxy_address, options).await;
    let (mut upstream, _) = timeout(Duration::from_secs(3), canary.accept())
        .await
        .unwrap()
        .unwrap();
    let received = header(&mut upstream).await.to_ascii_lowercase();
    assert!(received.starts_with("options /canary http/1.1\r\n"));
    assert!(received.contains(&format!("\r\nhost: {target}\r\n")));
    assert!(!received.contains("local-credential") && !received.contains("hop-header"));
    upstream
        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    assert!(header(&mut browser).await.starts_with("HTTP/1.1 204 "));
    let mut denied = request(
        proxy_address,
        format!("OPTIONS http://{blocked_address}/ HTTP/1.1\r\nHost: {target}\r\n\r\n"),
    )
    .await;
    assert!(header(&mut denied).await.starts_with("HTTP/1.1 403 "));
    assert!(blocked.accept().now_or_never().is_none());
    shutdown.cancel();
    service.await.unwrap().unwrap();
}

#[tokio::test]
async fn websocket_upgrade_carries_data_and_is_revoked_by_the_same_policy() {
    let canary = listener().await;
    let target = canary.local_addr().unwrap();
    let (proxy, proxy_address, shutdown, service) = proxy_for(format!("http://{target}")).await;
    install_policy(&proxy, "one", true).await;
    let mut browser = request(proxy_address, format!("GET ws://{target}/socket HTTP/1.1\r\nHost: {target}\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n")).await;
    let (mut upstream, _) = timeout(Duration::from_secs(3), canary.accept())
        .await
        .unwrap()
        .unwrap();
    let forwarded = header(&mut upstream).await.to_ascii_lowercase();
    assert!(forwarded.starts_with("get /socket http/1.1\r\n"));
    assert!(forwarded.contains("\r\nupgrade: websocket\r\n"));
    upstream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n").await.unwrap();
    assert!(header(&mut browser).await.starts_with("HTTP/1.1 101 "));
    upstream.write_all(&[0x81, 1, b'!']).await.unwrap();
    let mut data = [0; 3];
    timeout(Duration::from_secs(3), browser.read_exact(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data, [0x81, 1, b'!']);
    timeout(Duration::from_secs(3), install_policy(&proxy, "two", false))
        .await
        .unwrap();
    for socket in [&mut browser, &mut upstream] {
        let error = timeout(Duration::from_secs(3), socket.read_u8())
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
        ));
    }
    shutdown.cancel();
    service.await.unwrap().unwrap();
}
