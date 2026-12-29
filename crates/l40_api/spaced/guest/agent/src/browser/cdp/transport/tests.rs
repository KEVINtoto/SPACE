use pplx_space_spaced_guest_ui_model::ToolErrorCode;

use crate::browser::cdp::{CdpBrowser, CdpConfig};

use super::*;

#[test]
fn discovery_requires_the_chromium_uid_and_exact_loopback_endpoint() {
    let endpoint: SocketAddrV4 = "127.0.0.1:9222".parse().unwrap();
    let good =
        "   0: 0100007F:2406 00000000:0000 0A 00000000:00000000 00:00000000 00000000 1003 0 13505";
    let connected =
        "   1: 0100007F:2406 0100007F:7F83 01 00000000:00000000 00:00000000 00000000 1004 0 13506";
    let wildcard = good.replace("0100007F", "00000000");
    assert!(listener_owned(
        &format!("header\n{good}\n{connected}"),
        endpoint,
        1003
    ));
    assert!(!listener_owned(&format!("header\n{good}"), endpoint, 1004));
    assert!(!listener_owned(
        &format!("header\n{wildcard}"),
        endpoint,
        1003
    ));
    assert!(
        validate_websocket_url("ws://127.0.0.1:9222/devtools/browser/123-abc", endpoint).is_ok()
    );
    for url in [
        "ws://127.0.0.1:9223/devtools/browser/123-abc",
        "ws://127.0.0.1:9222/devtools/page/123-abc",
        "ws://example.test:9222/devtools/browser/123-abc",
    ] {
        assert!(validate_websocket_url(url, endpoint).is_err());
    }
}
