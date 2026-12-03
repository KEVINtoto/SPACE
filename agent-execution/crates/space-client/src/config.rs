use std::{env, net::Ipv4Addr, time::Duration};

use http::{HeaderValue, uri::PathAndQuery};
use percent_encoding::percent_decode_str;
use url::{Host, Url};

use crate::Error;

#[derive(Clone, Debug)]
pub struct SpaceConfig {
    pub(crate) api_url: Url,
    pub(crate) data_plane_url: Url,
    pub(crate) authorization: HeaderValue,
    pub request_timeout: Duration,
    pub poll_interval: Duration,
}

impl SpaceConfig {
    pub fn new(api_url: &str, data_plane_url: &str, api_token: &str) -> Result<Self, Error> {
        Ok(Self {
            api_url: base_url(api_url)?,
            data_plane_url: base_url(data_plane_url)?,
            authorization: bearer(api_token)?,
            request_timeout: Duration::from_secs(180),
            poll_interval: Duration::from_millis(250),
        })
    }

    pub fn from_env() -> Result<Self, Error> {
        fn optional(name: &'static str, default: &str) -> Result<String, Error> {
            match env::var(name) {
                Ok(value) => Ok(value),
                Err(env::VarError::NotPresent) => Ok(default.to_owned()),
                Err(_) => Err(Error::InvalidInput(name)),
            }
        }
        let api_url = optional("SPACE_API_URL", "http://127.0.0.1:8080")?;
        let data_plane_url = optional("SPACE_DATA_PLANE_URL", "http://127.0.0.1:8090")?;
        let token = env::var("SPACE_API_TOKEN")
            .map_err(|_| Error::InvalidInput("SPACE_API_TOKEN is required"))?;
        Self::new(&api_url, &data_plane_url, &token)
    }

    pub fn api_url(&self) -> &Url {
        &self.api_url
    }

    pub fn data_plane_url(&self) -> &Url {
        &self.data_plane_url
    }

    pub(crate) fn attachment_url(&self, advertised: &str, path: &str) -> Result<Url, Error> {
        let expected = endpoint(&self.data_plane_url, path);
        if advertised.starts_with('/') {
            return (advertised == expected.path())
                .then_some(expected)
                .ok_or(Error::UntrustedAttachment);
        }

        let (candidate, raw_path) =
            absolute_http_url(advertised).ok_or(Error::UntrustedAttachment)?;
        if candidate.origin() != expected.origin()
            || raw_path != expected.path()
            || candidate.path() != expected.path()
        {
            return Err(Error::UntrustedAttachment);
        }
        Ok(expected)
    }
}

pub(crate) fn bearer(token: &str) -> Result<HeaderValue, Error> {
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Error::InvalidInput("invalid bearer token"));
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| Error::InvalidInput("invalid bearer token"))?;
    value.set_sensitive(true);
    Ok(value)
}

fn absolute_http_url(raw: &str) -> Option<(Url, &str)> {
    if raw
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b == b'\\')
    {
        return None;
    }

    let (_, authority_and_path) = raw.split_once("://")?;
    let (authority, path) = match authority_and_path.find('/') {
        Some(index) => authority_and_path.split_at(index),
        None => (authority_and_path, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some((url, path))
}

fn base_url(raw: &str) -> Result<Url, Error> {
    let (mut url, path) = absolute_http_url(raw).ok_or(Error::InvalidInput(
        "SPACE URLs must be absolute HTTP(S) bases without credentials, query, or fragment",
    ))?;
    if url.scheme() == "http" {
        let loopback = match url.host() {
            Some(Host::Domain(host)) => host == "localhost",
            Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if !loopback {
            return Err(Error::InvalidInput(
                "SPACE URLs require HTTPS outside loopback",
            ));
        }
    }
    if url.path() != path || !safe_path(path) {
        return Err(Error::InvalidInput("invalid SPACE URL path prefix"));
    }
    let prefix = path.trim_end_matches('/');
    url.set_path(prefix);
    Ok(url)
}

/// Append a native route to the explicitly configured base path.
pub(crate) fn endpoint(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    url.set_path(&format!("{}{path}", base.path().trim_end_matches('/')));
    url
}

pub(crate) fn proxy_target(base: &Url, target: &PathAndQuery) -> Result<Url, Error> {
    let path = target.path();
    if !safe_path(path) || target.as_str().contains('#') {
        return Err(Error::InvalidInput("invalid port proxy path"));
    }
    let mut url = base.clone();
    url.set_path(&format!("{}{path}", base.path()));
    url.set_query(target.query());
    Ok(url)
}

fn safe_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && path.split('/').all(|segment| {
            let decoded: Vec<_> = percent_decode_str(segment).collect();
            decoded != b"."
                && decoded != b".."
                && !decoded
                    .iter()
                    .any(|b| matches!(b, b'/' | b'\\') || b.is_ascii_control())
        })
}
