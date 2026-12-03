use std::{fmt, time::Duration};

use agent_sandbox_protocol::policy::BatchSizeError;
use http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::models::{OperationRecord, OperationState};

const SUSPEND_UPLOAD_CONFLICT: &str = "sandbox has a suspend-snapshot upload in flight; retry the DELETE after the snapshot finalizes";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid input: {0}")]
    InvalidInput(&'static str),
    #[error(transparent)]
    FilePayload(#[from] BatchSizeError),
    #[error("SPACE attachment URL does not match the configured data plane and session path")]
    UntrustedAttachment,
    #[error("SPACE did not provide an HTTP bearer attachment for this session")]
    MissingAttachment,
    #[error("port session needs renewal before dispatch")]
    RenewalRequired,
    #[error("SPACE transport failed")]
    Transport(#[source] reqwest::Error),
    #[error(transparent)]
    Http(Box<HttpFailure>),
    #[error("SPACE response could not be decoded")]
    Decode(#[from] serde_json::Error),
    #[error("invalid SPACE response: {0}")]
    Protocol(&'static str),
    #[error("{0} deadline elapsed")]
    Deadline(&'static str),
    #[error("SPACE operation {} ended in {:?}", .0.id, .0.state)]
    OperationRejected(Box<OperationRecord>),
    #[error("SPACE command stream error ({})", .0.code)]
    CommandStream(Box<ApiFailure>),
    #[error("command stream ended without an observable exit")]
    CommandExitUnknown,
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        Self::Transport(error.without_url())
    }
}

impl Error {
    /// True when SPACE reports that DELETE raced an in-flight suspend upload.
    pub fn is_suspend_upload_conflict(&self) -> bool {
        match self {
            Error::OperationRejected(record) => {
                record.state == OperationState::Failed
                    && record.terminal_error_code.as_deref() == Some("conflict")
                    && record
                        .terminal_error
                        .as_ref()
                        .and_then(|error| error["message"].as_str())
                        == Some(SUSPEND_UPLOAD_CONFLICT)
            }
            Error::Http(failure) if failure.status == StatusCode::CONFLICT => {
                failure.error.as_ref().is_some_and(|err| {
                    err.code == "conflict" && err.message == SUSPEND_UPLOAD_CONFLICT
                })
            }
            _ => false,
        }
    }

    pub fn http_failure(&self) -> Option<&HttpFailure> {
        match self {
            Self::Http(failure) => Some(failure),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct HttpFailure {
    pub status: StatusCode,
    pub error: Option<ApiFailure>,
    pub retry_after: Option<Duration>,
}

impl fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SPACE returned HTTP {}", self.status)?;
        if let Some(error) = &self.error {
            write!(f, " ({})", error.code)?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpFailure {}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApiFailure {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<ErrorDetail>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorDetail {
    pub key: String,
    pub value: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ErrorBody {
    DataPlane { error: ApiFailure },
    Management(ApiFailure),
}

impl ErrorBody {
    pub(crate) fn into_failure(self) -> ApiFailure {
        match self {
            Self::DataPlane { error } | Self::Management(error) => error,
        }
    }
}
