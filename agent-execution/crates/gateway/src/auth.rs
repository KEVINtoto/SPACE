use std::{collections::BTreeSet, sync::Arc};

use http::{HeaderMap, header};
use sha2::{Digest, Sha256};
use subtle::{Choice, ConstantTimeEq};
use url::Url;

use crate::ConfigError;

#[derive(Clone)]
pub struct HttpAuth {
    tokens: Arc<[[u8; 32]]>,
    origins: Arc<BTreeSet<String>>,
    hosts: Arc<Vec<String>>,
}

impl HttpAuth {
    pub fn new<'a>(
        tokens: impl IntoIterator<Item = &'a str>,
        origins: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, ConfigError> {
        let tokens = tokens
            .into_iter()
            .map(|token| {
                if token.is_empty()
                    || !token
                        .bytes()
                        .all(|byte| byte.is_ascii_graphic() && byte != b',')
                {
                    return Err(ConfigError::Invalid("GATEWAY_API_TOKENS"));
                }
                Ok(Sha256::digest(token).into())
            })
            .collect::<Result<Vec<[u8; 32]>, _>>()?;
        if tokens.is_empty() {
            return Err(ConfigError::Invalid("GATEWAY_API_TOKENS"));
        }
        let mut normalized = BTreeSet::new();
        let mut hosts = BTreeSet::from([
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "[::1]".to_owned(),
        ]);
        for entry in origins {
            let (url, origin) =
                parse_origin(entry).ok_or(ConfigError::Invalid("GATEWAY_MCP_ORIGINS"))?;
            let host = url
                .host_str()
                .ok_or(ConfigError::Invalid("GATEWAY_MCP_ORIGINS"))?;
            let authority = url
                .port()
                .map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"));
            hosts.insert(authority);
            normalized.insert(origin);
        }
        if normalized.is_empty() {
            return Err(ConfigError::Invalid("GATEWAY_MCP_ORIGINS"));
        }
        Ok(Self {
            tokens: tokens.into(),
            origins: Arc::new(normalized),
            hosts: Arc::new(hosts.into_iter().collect()),
        })
    }

    pub(crate) fn valid_bearer(&self, headers: &HeaderMap) -> bool {
        let Some(value) = single_header(headers, header::AUTHORIZATION) else {
            return false;
        };
        let Some((scheme, token)) = value.split_once(' ') else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("bearer")
            || token.is_empty()
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return false;
        }
        let digest: [u8; 32] = Sha256::digest(token).into();
        let matches = self.tokens.iter().fold(Choice::from(0), |found, expected| {
            found | expected.ct_eq(&digest)
        });
        bool::from(matches)
    }

    pub(crate) fn valid_origin(&self, headers: &HeaderMap) -> bool {
        single_header(headers, header::ORIGIN)
            .and_then(parse_origin)
            .is_some_and(|(_, origin)| self.origins.contains(&origin))
    }

    pub(crate) fn hosts(&self) -> Vec<String> {
        self.hosts.as_ref().clone()
    }

    pub(crate) fn all_https(&self) -> bool {
        self.origins
            .iter()
            .all(|origin| origin.starts_with("https://"))
    }
}

fn single_header(headers: &HeaderMap, header: http::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(header).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_none() {
        Some(value)
    } else {
        None
    }
}

fn parse_origin(raw: &str) -> Option<(Url, String)> {
    let (_, authority) = raw.split_once("://")?;
    if authority.is_empty()
        || authority.contains('@')
        || raw.bytes().any(|byte| {
            byte.is_ascii_whitespace() || byte.is_ascii_control() || byte == b'\\' || byte == b','
        })
    {
        return None;
    }
    // The raw authority must never contain a path that URL parsing could normalize.
    if authority.trim_end_matches('/').contains('/') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    Some((url, origin))
}
