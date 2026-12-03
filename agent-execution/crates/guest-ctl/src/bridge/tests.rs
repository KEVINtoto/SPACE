use super::*;

fn parse(args: &[&str]) -> Result<Command, BridgeError> {
    Command::parse(args.iter().map(OsString::from))
}

#[tokio::test]
async fn health_builds_a_loopback_request_without_accessing_the_token() {
    let client = Client::new();
    for (service, origin) in [("browser", "127.0.0.1:891"), ("computer", "127.0.0.1:892")] {
        let request = parse(&["--service", service, "--op", "health"])
            .unwrap()
            .request(&client, &Spool::guest())
            .unwrap();
        assert_eq!(request.method(), Method::GET);
        assert_eq!(request.url().as_str(), format!("http://{origin}/healthz"));
        assert!(!request.headers().contains_key(GUEST_TOKEN_HEADER));
        assert!(request.body().is_none());
    }
}

#[test]
fn command_arguments_cannot_extend_the_service_or_operation_whitelist() {
    for args in [
        &["--service", "browser", "--op", "health", "--port", "15321"][..],
        &[
            "--service",
            "browser",
            "--op",
            "health",
            "--request-file",
            "/tmp/test.json",
        ],
        &["--service", "browser", "--op", "health", "--op", "action"],
        &["--service", "example.org", "--op", "health"],
        &[
            "--service",
            "browser",
            "--op",
            "cancel",
            "--action-id",
            "../policy",
        ],
        &[
            "--service",
            "computer",
            "--op",
            "set-policy",
            "--request-file",
            "/tmp/test.json",
        ],
    ] {
        assert!(matches!(parse(args), Err(BridgeError::Arguments(_))));
    }
}

#[test]
fn bridge_keeps_guest_status_separate_from_cli_failures() {
    let encoded =
        encode_reply(409, br#" { "code": "SESSION_EXPIRED" } "#, &Spool::guest()).unwrap();
    let reply: BridgeReply = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(reply.status_code, 409);
    assert_eq!(reply.body, serde_json::json!({ "code": "SESSION_EXPIRED" }));
    assert!(matches!(
        encode_reply(200, b"partial JSON", &Spool::guest()),
        Err(BridgeError::InvalidResponse)
    ));
}
