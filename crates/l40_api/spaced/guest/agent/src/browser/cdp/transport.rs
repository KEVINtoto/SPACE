use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    sync::{broadcast, mpsc, oneshot},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;
use url::Url;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DISCOVERY_LIMIT: usize = 16 * 1024;
const MESSAGE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CdpError {
    #[error("CDP listener ownership could not be verified")]
    Listener,
    #[error("CDP connection is unavailable")]
    Disconnected,
    #[error("CDP command timed out")]
    Timeout,
    #[error("CDP command was cancelled")]
    Cancelled,
    #[error("CDP command was rejected ({0})")]
    Rejected(i64),
    #[error("CDP response did not match the expected shape")]
    Response,
}

pub(crate) struct Connection {
    commands: mpsc::Sender<Command>,
    events: broadcast::Receiver<Event>,
    synthetic_documents: SyntheticDocuments,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Event {
    pub method: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub params: Value,
}

type SyntheticDocuments = Arc<Mutex<HashMap<String, String>>>;

pub(crate) struct SyntheticDocument {
    session_id: String,
    documents: SyntheticDocuments,
}

impl Drop for SyntheticDocument {
    fn drop(&mut self) {
        self.documents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&self.session_id);
    }
}

struct Command {
    session_id: Option<String>,
    method: &'static str,
    params: Value,
    reply: oneshot::Sender<Result<Value, CdpError>>,
}

impl Connection {
    pub async fn connect(
        http: &reqwest::Client,
        endpoint: SocketAddrV4,
        chromium_uid: u32,
    ) -> Result<Self, CdpError> {
        Self::connect_checked(http, endpoint, || verify_listener(endpoint, chromium_uid)).await
    }

    pub(crate) async fn connect_checked<F, Fut>(
        http: &reqwest::Client,
        endpoint: SocketAddrV4,
        verify: F,
    ) -> Result<Self, CdpError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<(), CdpError>>,
    {
        let ws = timeout(CONNECT_TIMEOUT, async {
            verify().await?;
            let response = http
                .get(format!("http://{endpoint}/json/version"))
                .send()
                .await
                .map_err(|_| CdpError::Disconnected)?;
            if !response.status().is_success() {
                return Err(CdpError::Disconnected);
            }
            let mut bytes = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| CdpError::Disconnected)?;
                if bytes.len() + chunk.len() > DISCOVERY_LIMIT {
                    return Err(CdpError::Response);
                }
                bytes.extend_from_slice(&chunk);
            }
            let value: Value = serde_json::from_slice(&bytes).map_err(|_| CdpError::Response)?;
            let url = validate_websocket_url(
                value
                    .get("webSocketDebuggerUrl")
                    .unwrap_or(&serde_json::Value::Null)
                    .as_str()
                    .ok_or(CdpError::Response)?,
                endpoint,
            )?;
            verify().await?;
            let socket = TcpStream::connect(endpoint)
                .await
                .map_err(|_| CdpError::Disconnected)?;
            let config = WebSocketConfig::default()
                .max_message_size(Some(MESSAGE_LIMIT))
                .max_frame_size(Some(MESSAGE_LIMIT));
            let (ws, _) = client_async_with_config(url.as_str(), socket, Some(config))
                .await
                .map_err(|_| CdpError::Disconnected)?;
            verify().await?;
            Ok(ws)
        })
        .await
        .map_err(|_| CdpError::Timeout)??;

        let (commands, receiver) = mpsc::channel(32);
        let (events, initial_events) = broadcast::channel(512);
        let synthetic_documents = SyntheticDocuments::default();
        tokio::spawn(drive_socket(
            ws,
            receiver,
            events,
            synthetic_documents.clone(),
        ));
        Ok(Self {
            commands,
            events: initial_events,
            synthetic_documents,
        })
    }

    pub fn connected(&self) -> bool {
        !self.commands.is_closed()
    }

    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events.resubscribe()
    }

    pub fn synthetic_document(&self, session_id: &str, url: &str) -> SyntheticDocument {
        self.synthetic_documents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(session_id.into(), url.into());
        SyntheticDocument {
            session_id: session_id.into(),
            documents: self.synthetic_documents.clone(),
        }
    }

    pub async fn call(
        &self,
        session_id: Option<&str>,
        method: &'static str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, CdpError> {
        let (reply, result) = oneshot::channel();
        let command = Command {
            session_id: session_id.map(str::to_owned),
            method,
            params,
            reply,
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CdpError::Cancelled),
            result = timeout(COMMAND_TIMEOUT, async {
                self.commands.send(command).await.map_err(|_| CdpError::Disconnected)?;
                result.await.map_err(|_| CdpError::Disconnected)?
            }) => result.map_err(|_| CdpError::Timeout)?,
        }
    }
}

async fn drive_socket(
    mut ws: WebSocketStream<TcpStream>,
    mut commands: mpsc::Receiver<Command>,
    events: broadcast::Sender<Event>,
    synthetic_documents: SyntheticDocuments,
) {
    let mut replies = HashMap::<u64, oneshot::Sender<Result<Value, CdpError>>>::new();
    let mut id = 0_u64;
    loop {
        let next = tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                if command.reply.is_closed() { continue; }
                replies.retain(|_, reply| !reply.is_closed());
                id += 1;
                let payload = command_json(id, command.session_id.as_deref(), command.method, command.params);
                replies.insert(id, command.reply);
                Some(payload)
            }
            message = ws.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else { break };
                        if let Some(response_id) = value.get("id").unwrap_or(&serde_json::Value::Null).as_u64() {
                            if let Some(reply) = replies.remove(&response_id) {
                                let response = if let Some(result) = value.get("result") {
                                    Ok(result.clone())
                                } else if let Some(code) = value
                                    .get("error")
                                    .and_then(|error| error.get("code"))
                                    .and_then(serde_json::Value::as_i64)
                                {
                                    Err(CdpError::Rejected(code))
                                } else {
                                    Err(CdpError::Response)
                                };
                                let _ = reply.send(response);
                            }
                            continue;
                        }
                        let Ok(event) = serde_json::from_value::<Event>(value) else { continue };
                        if event.method == "Fetch.requestPaused" {
                            id += 1;
                            fetch_command(id, &event, &synthetic_documents)
                        } else {
                            let _ = events.send(event);
                            None
                        }
                    }
                    Some(Ok(Message::Ping(_))) => {
                        if !matches!(timeout(CONNECT_TIMEOUT, ws.flush()).await, Ok(Ok(()))) {
                            break;
                        }
                        None
                    }
                    Some(Ok(Message::Pong(_))) => None,
                    _ => break,
                }
            }
        };
        if let Some(payload) = next
            && !matches!(
                timeout(
                    CONNECT_TIMEOUT,
                    ws.send(Message::Text(payload.to_string().into()))
                )
                .await,
                Ok(Ok(()))
            )
        {
            break;
        }
    }
}

fn command_json(id: u64, session: Option<&str>, method: &str, params: Value) -> Value {
    let mut value = json!({ "id": id, "method": method, "params": params });
    if let Some(session) = session {
        value
            .as_object_mut()
            .expect("JSON object")
            .insert("sessionId".into(), json!(session));
    }
    value
}

fn fetch_command(id: u64, event: &Event, synthetic: &SyntheticDocuments) -> Option<Value> {
    let session = event.session_id.as_deref()?;
    let request_id = event
        .params
        .get("requestId")
        .unwrap_or(&serde_json::Value::Null)
        .as_str()?;
    let url = event
        .params
        .get("request")
        .and_then(|request| request.get("url"))
        .and_then(serde_json::Value::as_str)?;
    let synthetic_match = synthetic
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(session)
        .is_some_and(|expected| expected == url);
    let (method, params) = if synthetic_match {
        (
            "Fetch.fulfillRequest",
            json!({
                "requestId": request_id,
                "responseCode": 200,
                "responseHeaders": [{"name":"Content-Type", "value":"text/html"}],
                "body": "PCFET0NUWVBFIGh0bWw+"
            }),
        )
    } else if Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https" | "data" | "blob") || url.as_str() == "about:blank"
    }) {
        ("Fetch.continueRequest", json!({ "requestId": request_id }))
    } else {
        (
            "Fetch.failRequest",
            json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
        )
    };
    Some(command_json(id, Some(session), method, params))
}

async fn verify_listener(endpoint: SocketAddrV4, uid: u32) -> Result<(), CdpError> {
    let table = tokio::fs::read_to_string("/proc/net/tcp")
        .await
        .map_err(|_| CdpError::Listener)?;
    listener_owned(&table, endpoint, uid)
        .then_some(())
        .ok_or(CdpError::Listener)
}

fn listener_owned(table: &str, endpoint: SocketAddrV4, uid: u32) -> bool {
    if endpoint.ip() != &Ipv4Addr::LOCALHOST || endpoint.port() == 0 {
        return false;
    }
    let listen = format!("0100007F:{:04X}", endpoint.port());
    let wildcard = format!("00000000:{:04X}", endpoint.port());
    let mut matched = false;
    for line in table.lines().skip(1) {
        let fields: Vec<_> = line.split_ascii_whitespace().take(8).collect();
        if fields.len() != 8 || fields.get(3) != Some(&"0A") {
            continue;
        }
        let local = fields.get(1).copied().unwrap_or("");
        let owner = fields.get(7).copied().unwrap_or("");
        if local == wildcard || local == listen && owner.parse() != Ok(uid) {
            return false;
        }
        matched |= local == listen;
    }
    matched
}

fn validate_websocket_url(raw: &str, endpoint: SocketAddrV4) -> Result<Url, CdpError> {
    let url = Url::parse(raw).map_err(|_| CdpError::Response)?;
    let browser_id = url.path().strip_prefix("/devtools/browser/");
    if endpoint.ip() != &Ipv4Addr::LOCALHOST
        || endpoint.port() == 0
        || url.scheme() != "ws"
        || url.host() != Some(url::Host::Ipv4(*endpoint.ip()))
        || url.port_or_known_default() != Some(endpoint.port())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !browser_id.is_some_and(|id| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(CdpError::Response);
    }
    Ok(url)
}

#[cfg(test)]
mod tests;
