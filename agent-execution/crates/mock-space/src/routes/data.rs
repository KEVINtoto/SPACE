use std::{convert::Infallible, time::Duration};

use agent_space_client::{models::SessionKind, sse::ServerFrame};
use axum::{
    Router,
    body::Body,
    extract::{Path, Request, State},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{any, get},
};
use http::{HeaderMap, StatusCode, header};
use hyper_util::rt::TokioIo;
use jiff::Timestamp;
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::time::{sleep, timeout};

use crate::{
    MockSpace,
    state::{Fault, NextFrame, SessionEntry, bearer_matches},
};

pub fn data_plane(mock: MockSpace) -> Router {
    Router::new()
        .route("/v1/sessions/{id}/events", get(events))
        .route("/v1/sessions/{id}/proxy", any(proxy))
        .route("/v1/sessions/{id}/proxy/", any(proxy))
        .route("/v1/sessions/{id}/proxy/{*path}", any(proxy))
        .with_state(mock)
}

fn authorize(
    mock: &MockSpace,
    id: &str,
    kind: SessionKind,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<SessionEntry, Fault> {
    if query.is_some_and(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .any(|(name, _)| matches!(name.as_ref(), "token" | "access_token" | "data_plane_token"))
    }) {
        return Err(Fault::invalid(
            "data-plane tokens must not be sent in query strings",
        ));
    }
    let state = mock.lock();
    let now = Timestamp::now();
    let authorized = state.sessions.get(id).filter(|session| {
        session.public.kind == kind
            && !session.expired(now)
            && !session.revoked.is_cancelled()
            && session.public.attach.as_ref().is_some_and(|attach| {
                attach.expires_at > now
                    && (bearer_matches(headers, &attach.token)
                        || (!headers.contains_key(header::AUTHORIZATION)
                            && protocols(headers).any(|value| {
                                bool::from(value.as_bytes().ct_eq(attach.token.as_bytes()))
                            })))
            })
    });
    authorized.cloned().ok_or_else(|| {
        Fault::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "invalid or expired data-plane token",
        )
    })
}

fn protocols(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        .filter(|value| !value.is_empty())
}

async fn events(
    State(mock): State<MockSpace>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let result = async move {
        let session = authorize(
            &mock,
            &id,
            SessionKind::Process,
            request.headers(),
            request.uri().query(),
        )?;
        let last = request
            .headers()
            .get("last-event-id")
            .map(|value| {
                value
                    .to_str()
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                    .and_then(|cursor| u64::try_from(cursor).ok())
                    .ok_or_else(|| Fault::invalid("invalid Last-Event-ID"))
            })
            .transpose()?;
        open_events(&mock, session, last, false).await
    }
    .await;
    result.unwrap_or_else(Fault::data_response)
}

pub(super) fn accepts_events(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|range| {
            let mut values = range.split(';').map(str::trim);
            values
                .next()
                .is_some_and(|mime| mime.eq_ignore_ascii_case("text/event-stream"))
                && !values.any(|value| {
                    value
                        .strip_prefix("q=")
                        .is_some_and(|q| q.parse::<f64>() == Ok(0.0))
                })
        })
}

pub(super) async fn open_events(
    mock: &MockSpace,
    session: SessionEntry,
    last_event: Option<u64>,
    inline: bool,
) -> Result<Response, Fault> {
    let (execution, sandbox_cancel) = {
        let state = mock.lock();
        let sandbox = state.running(&session.public.sandbox_id)?;
        (sandbox.execution.clone(), sandbox.cancel.clone())
    };
    let id = session.public.id.clone();
    let bootstrap = inline.then(|| session.handle());
    let ttl = lease_remaining(&session);
    let command = session
        .command
        .ok_or_else(|| Fault::missing("session not found"))?;
    if command.retention_elapsed(mock.config().exited_process_ttl) {
        return Err(Fault::missing("process not found"));
    }
    let attachment = command.claim()?;
    command.start(&id, execution).await?;
    let mut changed = command.subscribe();
    let stream = async_stream::stream! {
        let _attachment = attachment;
        let mut cursor = last_event.unwrap_or(0);
        let mut resumed = last_event.is_some();
        let mut truncated = false;
        let expires = sleep(ttl);
        tokio::pin!(expires);
        if let Some(handle) = bootstrap {
            let data = json!({ "type": "command", "command": handle });
            yield Ok::<_, Infallible>(Event::default().event("command").data(data.to_string()));
        }
        yield Ok::<_, Infallible>(event("attached", None, &ServerFrame::Attached {
            session_id: id, route_generation: 1, current_node_id: "mock-node".into(),
        }));
        loop {
            if session.revoked.is_cancelled() || sandbox_cancel.is_cancelled() {
                break;
            }
            match command.next_frame(cursor, resumed) {
                NextFrame::Frame(id, mut frame) => {
                    cursor = id;
                    resumed = true;
                    if let ServerFrame::ProcessExited { output_truncated, .. } = &mut frame {
                        *output_truncated |= truncated;
                    }
                    yield Ok(event(frame_name(&frame), Some(id), &frame));
                }
                NextFrame::Resync(position) => {
                    cursor = position;
                    resumed = true;
                    truncated = true;
                    yield Ok(event("resync_required", Some(cursor), &ServerFrame::ResyncRequired {
                        reason: "cursor_out_of_window".into(),
                    }));
                }
                NextFrame::End => break,
                NextFrame::Wait => {
                    tokio::select! {
                        _ = &mut expires => break,
                        () = session.revoked.cancelled() => break,
                        () = sandbox_cancel.cancelled() => break,
                        update = changed.changed() => if update.is_err() { break; },
                    }
                }
            }
        }
    };
    let response = Sse::new(stream).keep_alive(KeepAlive::default());
    if inline {
        Ok((StatusCode::CREATED, response).into_response())
    } else {
        Ok(response.into_response())
    }
}

fn frame_name(frame: &ServerFrame) -> &'static str {
    match frame {
        ServerFrame::Attached { .. } => "attached",
        ServerFrame::ProcessStarted { .. } => "process_started",
        ServerFrame::Stdout { .. } => "stdout",
        ServerFrame::Stderr { .. } => "stderr",
        ServerFrame::ProcessExited { .. } => "process_exited",
        ServerFrame::Error { .. } => "error",
        ServerFrame::ResyncRequired { .. } => "resync_required",
        ServerFrame::Closed { .. } => "closed",
        ServerFrame::Unknown => "unknown",
    }
}

fn event(name: &str, id: Option<u64>, frame: &ServerFrame) -> Event {
    let mut event = Event::default()
        .event(name)
        .data(serde_json::to_string(frame).expect("finite SSE payload"));
    if let Some(id) = id {
        event = event.id(id.to_string());
    }
    event
}

fn lease_remaining(session: &SessionEntry) -> Duration {
    let expiry = session
        .public
        .attach
        .as_ref()
        .expect("authorized attachment")
        .expires_at;
    let expiry = session
        .public
        .expires_at
        .map_or(expiry, |session_expiry| expiry.min(session_expiry));
    Duration::try_from(expiry.duration_since(Timestamp::now())).unwrap_or_default()
}

async fn proxy(State(mock): State<MockSpace>, mut request: Request) -> Response {
    forward(&mock, &mut request)
        .await
        .unwrap_or_else(Fault::data_response)
}

async fn forward(mock: &MockSpace, request: &mut Request) -> Result<Response, Fault> {
    let tail = request
        .uri()
        .path()
        .strip_prefix("/v1/sessions/")
        .ok_or_else(|| Fault::missing("session not found"))?;
    let (id, path) = tail
        .split_once("/proxy")
        .ok_or_else(|| Fault::missing("session not found"))?;
    if !mock.config().port_sessions_enabled {
        return Err(Fault::missing("port sessions are disabled"));
    }
    let session = authorize(
        mock,
        id,
        SessionKind::Port,
        request.headers(),
        request.uri().query(),
    )?;
    if session.public.target_protocol.as_deref() != Some("http") {
        return Err(Fault::invalid("the proxy target is not an HTTP port"));
    }
    let (addr, sandbox_cancel) = {
        let state = mock.lock();
        let sandbox = state.running(&session.public.sandbox_id)?;
        let port = session
            .public
            .target_port
            .ok_or_else(|| Fault::invalid("port is missing"))?;
        let addr = sandbox
            .ports
            .get(&port)
            .copied()
            .or_else(|| sandbox.execution.port(port))
            .ok_or_else(upstream_error)?;
        (addr, sandbox.cancel.clone())
    };

    let mut url = url::Url::parse(&format!("http://{addr}")).expect("registered socket address");
    url.set_path(if path.is_empty() { "/" } else { path });
    url.set_query(request.uri().query());
    let mut request_headers = request.headers().clone();
    let upgrading = request_headers
        .get(header::UPGRADE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|upgrade| upgrade.eq_ignore_ascii_case("websocket"));
    let upgrade = upgrading.then(|| hyper::upgrade::on(&mut *request));
    let remaining = lease_remaining(&session);
    strip_hop_headers(&mut request_headers, upgrading);
    request_headers.remove(header::HOST);
    request_headers.remove(header::AUTHORIZATION);
    let protocols = protocols(&request_headers)
        .filter(|value| !value.starts_with("dpt_"))
        .collect::<Vec<_>>()
        .join(", ");
    request_headers.remove(header::SEC_WEBSOCKET_PROTOCOL);
    if !protocols.is_empty() {
        request_headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            protocols
                .parse()
                .map_err(|_| Fault::invalid("invalid WebSocket protocols"))?,
        );
    }
    let body = std::mem::take(request.body_mut());
    let outgoing = mock
        .egress()
        .request(request.method().clone(), url)
        .headers(request_headers)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()));
    let mut upstream = timeout(remaining.min(Duration::from_secs(180)), outgoing.send())
        .await
        .map_err(|_| upstream_error())?
        .map_err(|_| upstream_error())?;
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    let upgraded = status == StatusCode::SWITCHING_PROTOCOLS && upgrading;
    strip_hop_headers(&mut headers, upgraded);
    let body = if upgraded {
        let incoming = upgrade.expect("upgrade request");
        let revoke = session.revoked.clone();
        tokio::spawn(async move {
            let bridge = async {
                if let (Ok(incoming), Ok(mut outgoing)) = tokio::join!(incoming, upstream.upgrade())
                {
                    let _ =
                        tokio::io::copy_bidirectional(&mut TokioIo::new(incoming), &mut outgoing)
                            .await;
                }
            };
            tokio::select! {
                () = revoke.cancelled() => {},
                () = sandbox_cancel.cancelled() => {},
                _ = timeout(remaining, bridge) => {},
            }
        });
        Body::empty()
    } else {
        let stream = async_stream::stream! {
            let expires = sleep(remaining);
            tokio::pin!(expires);
            loop {
                tokio::select! {
                    () = session.revoked.cancelled() => break,
                    () = sandbox_cancel.cancelled() => break,
                    () = &mut expires => break,
                    chunk = upstream.chunk() => {
                        match chunk {
                            Ok(Some(chunk)) => yield Ok::<_, reqwest::Error>(chunk),
                            Ok(None) => break,
                            Err(error) => { yield Err(error); break; }
                        }
                    }
                }
            }
        };
        Body::from_stream(stream)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response)
}

fn strip_hop_headers(headers: &mut HeaderMap, upgrade: bool) {
    let connection_headers = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| header::HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect::<Vec<_>>();
    for name in connection_headers {
        if !upgrade || name != header::UPGRADE {
            headers.remove(name);
        }
    }
    for name in [
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
    ] {
        headers.remove(name);
    }
    if upgrade {
        headers.insert(
            header::CONNECTION,
            http::HeaderValue::from_static("upgrade"),
        );
    } else {
        headers.remove(header::CONNECTION);
        headers.remove(header::UPGRADE);
    }
}

fn upstream_error() -> Fault {
    Fault::new(
        StatusCode::BAD_GATEWAY,
        "backend_stream_error",
        "registered port backend is unavailable",
    )
}
