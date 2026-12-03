use std::{env, time::Duration};

use agent_space_client::SpaceConfig;
use reqwest::{StatusCode, Url, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use super::{Result, TEMPLATE, recipe::valid_digest};

const RESPONSE_LIMIT: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub(super) struct Client {
    base: Url,
    http: reqwest::Client,
}

#[derive(Deserialize, Serialize)]
struct BuildJob {
    job_id: Uuid,
    template_name: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum BuildState {
    Pending,
    Running,
    Succeeded,
    Failed,
    PublishFailed,
    Unspecified,
}

#[derive(Deserialize, Serialize)]
pub(super) struct BuildStatus {
    #[serde(flatten)]
    job: BuildJob,
    state: BuildState,
    content_hash: Option<String>,
}

impl BuildStatus {
    pub(super) fn reference(&self) -> Result<String> {
        let id = self.job.job_id;
        match self.state {
            BuildState::Succeeded => self
                .content_hash
                .as_deref()
                .filter(|digest| valid_digest(digest))
                .map(|digest| format!("{TEMPLATE}@{digest}"))
                .ok_or_else(|| {
                    format!("successful build {id} omitted a valid content_hash").into()
                }),
            BuildState::Failed => Err(format!("build {id} failed").into()),
            BuildState::PublishFailed => {
                Err(format!("release publication for build {id} failed").into())
            }
            BuildState::Unspecified => {
                Err(format!("build {id} returned an unspecified state").into())
            }
            BuildState::Pending | BuildState::Running => {
                Err(format!("build {id} is still running").into())
            }
        }
    }

    fn terminal(&self) -> bool {
        !matches!(self.state, BuildState::Pending | BuildState::Running)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum RequestError {
    #[error("Admin API transport error: {0}")]
    Transport(reqwest::Error),
    #[error("Admin API returned HTTP {0}")]
    Http(StatusCode),
    #[error("Admin API response exceeded 64 KiB")]
    BodyTooLarge,
    #[error("Admin API returned an invalid build response")]
    InvalidResponse,
}

impl RequestError {
    fn transient(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Http(status) => {
                status.is_server_error() || *status == StatusCode::TOO_MANY_REQUESTS
            }
            _ => false,
        }
    }
}

impl Client {
    pub(super) fn from_env() -> Result<Self> {
        let url = env::var("SPACE_API_URL").map_err(|_| "SPACE_API_URL is required")?;
        let token = env::var("SPACE_API_TOKEN").map_err(|_| "SPACE_API_TOKEN is required")?;
        Self::new(&url, &token)
    }

    fn new(url: &str, token: &str) -> Result<Self> {
        let config = SpaceConfig::new(url, url, token)?;
        let base = config.api_url().clone();
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))?;
        auth.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth);
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        let mut http = reqwest::Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(30));
        if matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
            http = http.no_proxy();
        }
        Ok(Self {
            base,
            http: http.build()?,
        })
    }

    pub(super) async fn submit(&self, body: String) -> Result<Uuid> {
        let job: BuildJob = self
            .request(
                self.http
                    .post(self.job_url(None))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body),
                StatusCode::ACCEPTED,
            )
            .await?;
        if job.template_name != TEMPLATE || job.job_id.is_nil() {
            return Err(RequestError::InvalidResponse.into());
        }
        Ok(job.job_id)
    }

    pub(super) async fn status(&self, id: Uuid) -> std::result::Result<BuildStatus, RequestError> {
        let status: BuildStatus = self
            .request(self.http.get(self.job_url(Some(id))), StatusCode::OK)
            .await?;
        if status.job.template_name != TEMPLATE || status.job.job_id != id {
            return Err(RequestError::InvalidResponse);
        }
        Ok(status)
    }

    pub(super) async fn wait(&self, id: Uuid, budget: Duration) -> Result<BuildStatus> {
        self.poll(id, budget, POLL_INTERVAL).await
    }

    async fn poll(&self, id: Uuid, budget: Duration, interval: Duration) -> Result<BuildStatus> {
        timeout(budget, async {
            loop {
                match self.status(id).await {
                    Ok(status) if status.terminal() => return Ok(status),
                    Ok(_) => (),
                    Err(error) if error.transient() => (),
                    Err(error) => return Err(error.into()),
                }
                sleep(interval).await;
            }
        })
        .await
        .map_err(|_| {
            format!(
                "timed out polling build {id}. Inspect with publish_template status --job-id {id}"
            )
        })?
    }

    fn job_url(&self, id: Option<Uuid>) -> Url {
        let mut url = self.base.clone();
        let mut path = url.path_segments_mut().expect("validated HTTP base URL");
        path.pop_if_empty()
            .extend(["admin", "api", "v1", "templates", TEMPLATE, "builds"]);
        if let Some(id) = id {
            path.push(&id.to_string());
        }
        drop(path);
        url
    }

    async fn request<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        expected: StatusCode,
    ) -> std::result::Result<T, RequestError> {
        let transport = |error: reqwest::Error| RequestError::Transport(error.without_url());
        let mut response = request.send().await.map_err(transport)?;
        if response.status() != expected {
            return Err(RequestError::Http(response.status()));
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            if chunk.len() > RESPONSE_LIMIT - bytes.len() {
                return Err(RequestError::BodyTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| RequestError::InvalidResponse)
    }
}

#[cfg(test)]
#[path = "admin_tests.rs"]
mod tests;
