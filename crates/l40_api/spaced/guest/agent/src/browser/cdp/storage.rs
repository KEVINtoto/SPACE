use std::{collections::BTreeSet, sync::Arc, time::Duration};

use pplx_space_spaced_guest_ui_model::{ToolError, ToolErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::error;

use super::{
    origins::MAX_ORIGINS,
    session::{Page, create_target, evaluate, http_origin},
    transport::{CdpError, Connection},
};

const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct StorageState {
    cookies: Vec<Value>,
    origins: Vec<OriginState>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OriginState {
    origin: String,
    local_storage: Vec<StorageEntry>,
}

#[derive(Serialize, Deserialize)]
struct StorageEntry {
    name: String,
    value: String,
}

pub(crate) async fn export(
    connection: Arc<Connection>,
    context: &str,
    origins: &BTreeSet<String>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    if origins.len() > MAX_ORIGINS {
        return Err(quota());
    }
    let cookies = connection
        .call(
            None,
            "Storage.getCookies",
            json!({
                "browserContextId": context
            }),
            cancel,
        )
        .await?;
    let cookies = cookies
        .get("cookies")
        .unwrap_or(&serde_json::Value::Null)
        .as_array()
        .ok_or(CdpError::Response)?
        .clone();
    let mut bytes = serde_json::to_vec(&cookies)
        .map_err(|_| CdpError::Response)?
        .len();
    if bytes > MAX_STATE_BYTES {
        return Err(quota());
    }
    let mut state = StorageState {
        cookies,
        origins: Vec::new(),
    };
    for origin in origins {
        let local_storage = at_origin(connection.clone(), context, origin, None, cancel).await?;
        let local_storage =
            serde_json::from_value(local_storage).map_err(|_| CdpError::Response)?;
        let origin_state = OriginState {
            origin: origin.clone(),
            local_storage,
        };
        bytes += serde_json::to_vec(&origin_state)
            .map_err(|_| CdpError::Response)?
            .len();
        if bytes > MAX_STATE_BYTES {
            return Err(quota());
        }
        state.origins.push(origin_state);
    }
    serde_json::to_value(state).map_err(|_| CdpError::Response.into())
}

pub(crate) async fn import(
    connection: Arc<Connection>,
    context: &str,
    raw: Value,
    cancel: &CancellationToken,
) -> Result<BTreeSet<String>, ToolError> {
    if serde_json::to_vec(&raw).map_err(|_| invalid_state())?.len() > MAX_STATE_BYTES {
        return Err(quota());
    }
    let state: StorageState = serde_json::from_value(raw).map_err(|_| invalid_state())?;
    if state.origins.len() > MAX_ORIGINS {
        return Err(quota());
    }
    let mut imported = BTreeSet::new();
    for item in &state.origins {
        if http_origin(&item.origin).as_deref() != Some(&item.origin)
            || !imported.insert(item.origin.clone())
        {
            return Err(invalid_state());
        }
    }

    let cookies: Vec<Value> = state
        .cookies
        .iter()
        .map(cookie_parameters)
        .collect::<Result<_, _>>()?;
    if !cookies.is_empty() {
        connection
            .call(
                None,
                "Storage.setCookies",
                json!({
                    "cookies": cookies,
                    "browserContextId": context
                }),
                cancel,
            )
            .await?;
    }
    for origin in &state.origins {
        at_origin(
            connection.clone(),
            context,
            &origin.origin,
            Some(&origin.local_storage),
            cancel,
        )
        .await?;
    }
    Ok(imported)
}

fn cookie_parameters(raw: &Value) -> Result<Value, ToolError> {
    let object = raw.as_object().ok_or_else(invalid_state)?;
    if raw
        .get("name")
        .unwrap_or(&serde_json::Value::Null)
        .as_str()
        .is_none()
        || raw
            .get("value")
            .unwrap_or(&serde_json::Value::Null)
            .as_str()
            .is_none()
    {
        return Err(invalid_state());
    }
    let mut result = serde_json::Map::new();
    for field in [
        "name",
        "value",
        "url",
        "domain",
        "path",
        "secure",
        "httpOnly",
        "sameSite",
        "priority",
        "sameParty",
        "sourceScheme",
        "sourcePort",
        "partitionKey",
    ] {
        if let Some(value) = object.get(field) {
            result.insert(field.into(), value.clone());
        }
    }
    if let Some(expires) = raw
        .get("expires")
        .unwrap_or(&serde_json::Value::Null)
        .as_f64()
        && expires > 0.0
    {
        result.insert("expires".into(), json!(expires));
    }
    Ok(Value::Object(result))
}

async fn at_origin(
    connection: Arc<Connection>,
    context: &str,
    origin: &str,
    write: Option<&[StorageEntry]>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    let identity = create_target(&connection, context, true, cancel).await?;
    let result = async {
        let page = Page::attach(connection.clone(), identity.clone(), cancel).await?;
        page.initialize(false, cancel).await?;
        page.call("Network.setBypassServiceWorker", json!({ "bypass": true }), cancel).await?;
        page.call("Network.setCacheDisabled", json!({ "cacheDisabled": true }), cancel).await?;
        // A private, offline document lets Chromium open the origin's own storage
        // without making a network request or executing the origin's page scripts.
        let document = format!("{origin}/.agent-storage-{}", uuid::Uuid::now_v7());
        let _intercept = connection.synthetic_document(&page.session, &document);
        page.navigate(&document, cancel).await?;
        let expression = if let Some(entries) = write {
            format!(
                "(() => {{ for (const entry of {}) localStorage.setItem(entry.name, entry.value); return null; }})()",
                json!(entries)
            )
        } else {
            "Array.from({length:localStorage.length}, (_,i)=>{const name=localStorage.key(i);return {name,value:localStorage.getItem(name)}})".into()
        };
        evaluate(&page, expression, false, cancel).await
    }.await;

    let closed = tokio::time::timeout(
        Duration::from_secs(2),
        connection.call(
            None,
            "Target.closeTarget",
            json!({ "targetId": identity.target }),
            &CancellationToken::new(),
        ),
    )
    .await;
    if !matches!(closed, Ok(Ok(ref value)) if value.get("success") == Some(&serde_json::Value::Bool(true)))
    {
        return Err(error(
            ToolErrorCode::OutcomeUnknown,
            "browser storage tab cleanup could not be confirmed",
        ));
    }
    result
}

fn quota() -> ToolError {
    error(
        ToolErrorCode::QuotaExceeded,
        "browser storage state exceeds its quota",
    )
}

fn invalid_state() -> ToolError {
    error(ToolErrorCode::InvalidInput, "invalid browser storage state")
}
