use std::{collections::BTreeSet, sync::Arc, time::Duration};

use pplx_space_spaced_guest_ui_model::{ToolError, ToolErrorCode, Viewport};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error;

use super::{
    input::PageIdentity,
    transport::{CdpError, Connection, Event},
};

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Target {
    pub target_id: String,
    pub browser_context_id: Option<String>,
    #[serde(rename = "type")]
    pub target_type: String,
    pub url: String,
    pub title: String,
}

pub(crate) async fn targets(
    connection: &Connection,
    cancel: &CancellationToken,
) -> Result<Vec<Target>, CdpError> {
    let result = connection
        .call(None, "Target.getTargets", json!({}), cancel)
        .await?;
    serde_json::from_value(
        result
            .get("targetInfos")
            .unwrap_or(&serde_json::Value::Null)
            .clone(),
    )
    .map_err(|_| CdpError::Response)
}

pub(crate) async fn live_contexts(
    connection: &Connection,
    cancel: &CancellationToken,
) -> Result<Vec<String>, ToolError> {
    let result = connection
        .call(None, "Target.getBrowserContexts", json!({}), cancel)
        .await?;
    serde_json::from_value(
        result
            .get("browserContextIds")
            .unwrap_or(&serde_json::Value::Null)
            .clone(),
    )
    .map_err(|_| CdpError::Response.into())
}

pub(crate) async fn context_exists(
    connection: &Connection,
    context: &str,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    validate_identifier(context)?;
    if !live_contexts(connection, cancel)
        .await?
        .iter()
        .any(|id| id == context)
    {
        return Err(session_expired());
    }
    Ok(())
}

pub(crate) async fn create_context(
    connection: &Connection,
    cancel: &CancellationToken,
) -> Result<String, ToolError> {
    let result = identity_mutation(
        connection,
        "Target.createBrowserContext",
        json!({ "disposeOnDetach": false }),
        cancel,
    )
    .await?;
    read_identifier(&result, "browserContextId")
}

pub(crate) async fn close_context(
    connection: &Connection,
    context: &str,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    identity_mutation(
        connection,
        "Target.disposeBrowserContext",
        json!({ "browserContextId": context }),
        cancel,
    )
    .await?;
    Ok(())
}

pub(crate) async fn create_target(
    connection: &Connection,
    context: &str,
    background: bool,
    cancel: &CancellationToken,
) -> Result<PageIdentity, ToolError> {
    let result = identity_mutation(
        connection,
        "Target.createTarget",
        json!({
            "browserContextId": context,
            "url": "about:blank",
            "background": background
        }),
        cancel,
    )
    .await?;
    Ok(PageIdentity {
        context: context.into(),
        target: read_identifier(&result, "targetId")?,
    })
}

async fn identity_mutation(
    connection: &Connection,
    method: &'static str,
    params: Value,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    if cancel.is_cancelled() {
        return Err(CdpError::Cancelled.into());
    }
    // After submission the acknowledgement is necessary to identify and clean
    // up a context or tab created concurrently with cancellation.
    connection
        .call(None, method, params, &CancellationToken::new())
        .await
        .map_err(Into::into)
}

pub(crate) fn find_target(
    targets: &[Target],
    context: &str,
    target: Option<&str>,
) -> Result<PageIdentity, ToolError> {
    if let Some(target) = target {
        validate_identifier(target)?;
    }
    let page = targets
        .iter()
        .find(|item| {
            item.target_type == "page"
                && item.browser_context_id.as_deref() == Some(context)
                && target.is_none_or(|id| item.target_id == id)
        })
        .ok_or_else(session_expired)?;
    validate_identifier(&page.target_id).map_err(|_| CdpError::Response)?;
    Ok(PageIdentity {
        context: context.into(),
        target: page.target_id.clone(),
    })
}

pub(crate) struct Page {
    pub connection: Arc<Connection>,
    pub identity: PageIdentity,
    pub session: String,
}

impl Page {
    pub async fn attach(
        connection: Arc<Connection>,
        identity: PageIdentity,
        cancel: &CancellationToken,
    ) -> Result<Self, ToolError> {
        let result = connection
            .call(
                None,
                "Target.attachToTarget",
                json!({
                    "targetId": identity.target,
                    "flatten": true
                }),
                cancel,
            )
            .await;
        let result = match result {
            Err(CdpError::Rejected(-32602 | -32000)) => return Err(session_expired()),
            result => result?,
        };
        let session = read_identifier(&result, "sessionId")?;
        Ok(Self {
            connection,
            identity,
            session,
        })
    }

    pub async fn call(
        &self,
        method: &'static str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        self.connection
            .call(Some(&self.session), method, params, cancel)
            .await
            .map_err(Into::into)
    }

    pub async fn close(self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.connection.call(
                None,
                "Target.detachFromTarget",
                json!({ "sessionId": self.session }),
                &CancellationToken::new(),
            ),
        )
        .await;
    }

    pub async fn initialize(
        &self,
        front: bool,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        self.call("Page.enable", json!({}), cancel).await?;
        self.call(
            "Fetch.enable",
            json!({
                "patterns": [{ "urlPattern": "*" }]
            }),
            cancel,
        )
        .await?;
        if front {
            self.call("Page.bringToFront", json!({}), cancel).await?;
        }
        Ok(())
    }

    pub async fn viewport(
        &self,
        viewport: Viewport,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        if !(1..=4096).contains(&viewport.width) || !(1..=4096).contains(&viewport.height) {
            return Err(error(
                ToolErrorCode::InvalidInput,
                "browser viewport must have dimensions from 1 to 4096",
            ));
        }
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": viewport.width,
                "height": viewport.height,
                "deviceScaleFactor": 1,
                "mobile": false
            }),
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn frame_tree(&self, cancel: &CancellationToken) -> Result<Value, ToolError> {
        Ok(self
            .call("Page.getFrameTree", json!({}), cancel)
            .await?
            .get("frameTree")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    pub async fn locator_world(&self, cancel: &CancellationToken) -> Result<i64, ToolError> {
        let tree = self.frame_tree(cancel).await?;
        let frame = tree
            .get("frame")
            .and_then(|frame| frame.get("id"))
            .and_then(serde_json::Value::as_str)
            .ok_or(CdpError::Response)?;
        let world = self
            .call(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame,
                    "worldName": "space-agent-locator",
                }),
                cancel,
            )
            .await?;
        world
            .get("executionContextId")
            .unwrap_or(&serde_json::Value::Null)
            .as_i64()
            .ok_or_else(|| CdpError::Response.into())
    }

    pub async fn navigate(&self, url: &str, cancel: &CancellationToken) -> Result<(), ToolError> {
        self.call(
            "Page.setLifecycleEventsEnabled",
            json!({ "enabled": true }),
            cancel,
        )
        .await?;
        let mut events = self.connection.events();
        let result = self
            .call("Page.navigate", json!({ "url": url }), cancel)
            .await?;
        if let Some(message) = result
            .get("errorText")
            .unwrap_or(&serde_json::Value::Null)
            .as_str()
        {
            let denied = matches!(
                message,
                "net::ERR_BLOCKED_BY_CLIENT"
                    | "net::ERR_BLOCKED_BY_ADMINISTRATOR"
                    | "net::ERR_TUNNEL_CONNECTION_FAILED"
                    | "net::ERR_PROXY_CONNECTION_FAILED"
            );
            return Err(error(
                if denied {
                    ToolErrorCode::PolicyDenied
                } else {
                    ToolErrorCode::GuestError
                },
                if denied {
                    "browser navigation was blocked by egress policy"
                } else {
                    "browser navigation failed"
                },
            ));
        }
        if let Some(loader) = result
            .get("loaderId")
            .unwrap_or(&serde_json::Value::Null)
            .as_str()
        {
            while let Some(event) = next_event(&mut events, cancel).await? {
                if event.session_id.as_deref() == Some(&self.session)
                    && event.method == "Page.lifecycleEvent"
                    && event
                        .params
                        .get("loaderId")
                        .and_then(serde_json::Value::as_str)
                        == Some(loader)
                    && event.params.get("name").and_then(serde_json::Value::as_str)
                        == Some("DOMContentLoaded")
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub async fn snapshot(&self, cancel: &CancellationToken) -> Result<Value, ToolError> {
        let metadata = self.metadata(cancel).await?;
        let result = self
            .call("Accessibility.getFullAXTree", json!({}), cancel)
            .await?;
        let nodes = result
            .get("nodes")
            .unwrap_or(&serde_json::Value::Null)
            .as_array()
            .ok_or(CdpError::Response)?;
        let ax: Vec<_> = nodes
            .iter()
            .filter(|node| node.get("ignored") == Some(&serde_json::Value::Bool(false)))
            .take(1500)
            .map(|node| {
                json!({
                    "id": node.get("nodeId").unwrap_or(&serde_json::Value::Null),
                    "parent_id": node.get("parentId").unwrap_or(&serde_json::Value::Null),
                    "role": node.get("role").and_then(|role| role.get("value")).cloned().unwrap_or(serde_json::Value::Null),
                    "name": node.get("name").and_then(|name| name.get("value")).cloned().unwrap_or(serde_json::Value::Null),
                    "value": node.get("value").and_then(|value| value.get("value")).cloned().unwrap_or(serde_json::Value::Null),
                })
            })
            .collect();
        Ok(json!({
            "url": metadata.url,
            "title": metadata.title,
            "ax": ax,
            "ax_truncated": nodes.iter().filter(|node| node.get("ignored") == Some(&serde_json::Value::Bool(false))).count() > ax.len()
        }))
    }

    pub async fn metadata(&self, cancel: &CancellationToken) -> Result<Target, ToolError> {
        let value = self
            .connection
            .call(
                None,
                "Target.getTargetInfo",
                json!({
                    "targetId": self.identity.target
                }),
                cancel,
            )
            .await?;
        serde_json::from_value(
            value
                .get("targetInfo")
                .unwrap_or(&serde_json::Value::Null)
                .clone(),
        )
        .map_err(|_| CdpError::Response.into())
    }

    pub async fn screenshot(
        &self,
        full_page: bool,
        cancel: &CancellationToken,
    ) -> Result<String, ToolError> {
        let mut params = json!({ "format": "png", "captureBeyondViewport": full_page });
        if full_page {
            let layout = self
                .call("Page.getLayoutMetrics", json!({}), cancel)
                .await?;
            let content = &layout
                .get("cssContentSize")
                .unwrap_or(&serde_json::Value::Null);
            let width = content
                .get("width")
                .unwrap_or(&serde_json::Value::Null)
                .as_f64()
                .ok_or(CdpError::Response)?;
            let height = content
                .get("height")
                .unwrap_or(&serde_json::Value::Null)
                .as_f64()
                .ok_or(CdpError::Response)?;
            if width * height > 16_000_000.0 || width <= 0.0 || height <= 0.0 {
                return Err(error(
                    ToolErrorCode::QuotaExceeded,
                    "full-page screenshot exceeds available pixel budget",
                ));
            }
            params.as_object_mut().expect("JSON object").insert(
                "clip".into(),
                json!({ "x": 0, "y": 0, "width": width, "height": height, "scale": 1 }),
            );
        }
        let value = self.call("Page.captureScreenshot", params, cancel).await?;
        let data = value
            .get("data")
            .unwrap_or(&serde_json::Value::Null)
            .as_str()
            .ok_or(CdpError::Response)?;
        if data.len() > 15 * 1024 * 1024 {
            return Err(error(
                ToolErrorCode::QuotaExceeded,
                "browser screenshot exceeds response budget",
            ));
        }
        Ok(data.into())
    }
}

pub(crate) async fn evaluate(
    page: &Page,
    expression: String,
    await_promise: bool,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    evaluate_in_world(page, &expression, await_promise, None, cancel).await
}

pub(crate) async fn evaluate_in_world(
    page: &Page,
    expression: &str,
    await_promise: bool,
    world: Option<i64>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let mut evaluation = json!({
        "expression": expression,
        "returnByValue": true,
        "awaitPromise": await_promise,
        "userGesture": world.is_none()
    });
    if let Some(world) = world {
        evaluation
            .as_object_mut()
            .expect("JSON object")
            .insert("contextId".into(), json!(world));
    }
    let value = page.call("Runtime.evaluate", evaluation, cancel).await?;
    if value.get("exceptionDetails").is_some() {
        return Err(error(
            ToolErrorCode::GuestError,
            "browser JavaScript evaluation failed",
        ));
    }
    Ok(value
        .get("result")
        .and_then(|result| result.get("value"))
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

pub(crate) async fn next_event(
    events: &mut broadcast::Receiver<Event>,
    cancel: &CancellationToken,
) -> Result<Option<Event>, ToolError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CdpError::Cancelled.into()),
        event = events.recv() => match event {
            Ok(event) => Ok(Some(event)),
            Err(broadcast::error::RecvError::Lagged(_)) => Err(error(ToolErrorCode::GuestError, "browser event stream exceeded its buffer")),
            Err(broadcast::error::RecvError::Closed) => Err(CdpError::Disconnected.into()),
        },
    }
}

pub(crate) fn child_frames(tree: &Value) -> BTreeSet<String> {
    fn visit(tree: &Value, ids: &mut BTreeSet<String>) {
        if let Some(id) = tree
            .get("frame")
            .and_then(|frame| frame.get("id"))
            .and_then(serde_json::Value::as_str)
        {
            ids.insert(id.into());
        }
        for child in tree
            .get("childFrames")
            .unwrap_or(&serde_json::Value::Null)
            .as_array()
            .into_iter()
            .flatten()
        {
            visit(child, ids);
        }
    }
    let mut identities = BTreeSet::new();
    visit(tree, &mut identities);
    identities
}

pub(crate) fn http_origin(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.origin().ascii_serialization())
}

pub(crate) fn validate_identifier(id: &str) -> Result<(), ToolError> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(error(
            ToolErrorCode::InvalidInput,
            "invalid browser context or page identifier",
        ));
    }
    Ok(())
}

pub(crate) fn session_expired() -> ToolError {
    error(
        ToolErrorCode::SessionExpired,
        "browser context or page no longer exists",
    )
}

fn read_identifier(value: &Value, key: &str) -> Result<String, ToolError> {
    let id = value[key].as_str().ok_or(CdpError::Response)?;
    validate_identifier(id).map_err(|_| CdpError::Response)?;
    Ok(id.into())
}

#[cfg(test)]
mod tests;
