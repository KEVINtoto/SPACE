use std::{net::IpAddr, str::FromStr};

use agent_space_client::network_policy::{
    EgressDefaultAction, EgressDestinationV1, EgressPolicyV1,
};
use http::{Method, Uri, uri::Authority};
use url::{Host, Url};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Origin {
    pub(super) scheme: Scheme,
    pub(super) host: Host<String>,
    pub(super) port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Scheme {
    Http,
    Https,
}

impl Origin {
    pub(super) fn request(method: &Method, uri: &Uri) -> Option<Self> {
        let authority = uri.authority()?;
        if *method == Method::CONNECT {
            if uri.scheme().is_some()
                || uri.path_and_query().is_some()
                || authority.port().is_none()
            {
                return None;
            }
            return Self::from_authority(Scheme::Https, authority);
        }
        // HTTPS uses CONNECT. Sending plain HTTP to an https:// URI would
        // silently change the security properties of the request.
        match uri.scheme_str()? {
            "http" | "ws" => Self::from_authority(Scheme::Http, authority),
            _ => None,
        }
    }

    fn from_authority(scheme: Scheme, authority: &Authority) -> Option<Self> {
        let scheme_name = match scheme {
            Scheme::Http => "http",
            Scheme::Https => "https",
        };
        let url = Url::parse(&format!("{scheme_name}://{authority}/")).ok()?;
        Self::from_url(scheme, &url)
    }

    pub(super) fn test_origin(value: &str) -> Option<Self> {
        let url = Url::parse(value).ok()?;
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return None;
        }
        let scheme = match url.scheme() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => return None,
        };
        let origin = Self::from_url(scheme, &url)?;
        match &origin.host {
            Host::Domain(domain) if domain == "localhost" => Some(origin),
            Host::Ipv4(address) if address.is_loopback() => Some(origin),
            Host::Ipv6(address) if address.is_loopback() => Some(origin),
            _ => None,
        }
    }

    fn from_url(scheme: Scheme, url: &Url) -> Option<Self> {
        if !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let host = match url.host()? {
            Host::Domain(domain) => {
                let domain = domain.strip_suffix('.').unwrap_or(domain);
                if domain.is_empty() || domain.ends_with('.') {
                    return None;
                }
                Host::Domain(domain.to_owned())
            }
            Host::Ipv4(address) => Host::Ipv4(address),
            Host::Ipv6(address) => Host::Ipv6(address),
        };
        let port = url.port_or_known_default()?;
        (port != 0).then_some(Self { scheme, host, port })
    }

    pub(super) fn authority(&self) -> String {
        let default = match self.scheme {
            Scheme::Http => 80,
            Scheme::Https => 443,
        };
        if self.port == default {
            self.host.to_string()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn matches(&self, rule: &EgressDestinationV1, ip: IpAddr) -> bool {
        match rule {
            EgressDestinationV1::Ip(expected) => canonical(*expected) == ip,
            EgressDestinationV1::Cidr(prefix) => prefix.contains(&ip),
            _ => self.matches_host(rule),
        }
    }

    fn matches_host(&self, rule: &EgressDestinationV1) -> bool {
        match rule {
            EgressDestinationV1::Domain(expected) => {
                matches!(&self.host, Host::Domain(domain) if domain == expected)
            }
            EgressDestinationV1::WildcardDomain(pattern) => {
                matches!(&self.host, Host::Domain(domain)
                if pattern.strip_prefix('*').is_some_and(|suffix| domain.ends_with(suffix)))
            }
            EgressDestinationV1::Ip(_) | EgressDestinationV1::Cidr(_) => false,
        }
    }
}

pub(super) fn may_resolve(policy: &EgressPolicyV1, origin: &Origin, exact_loopback: bool) -> bool {
    match origin.host {
        Host::Ipv4(address) => allowed(policy, origin, [address.into()], exact_loopback),
        Host::Ipv6(address) => allowed(policy, origin, [address.into()], exact_loopback),
        Host::Domain(_) => {
            !policy.deny.iter().any(|rule| origin.matches_host(rule))
                && (policy.default_action == EgressDefaultAction::Allow
                    || policy.allow.iter().any(|rule| {
                        matches!(
                            rule,
                            EgressDestinationV1::Ip(_) | EgressDestinationV1::Cidr(_)
                        ) || origin.matches_host(rule)
                    }))
        }
    }
}

pub(super) fn allowed(
    policy: &EgressPolicyV1,
    origin: &Origin,
    addresses: impl IntoIterator<Item = IpAddr>,
    exact_loopback: bool,
) -> bool {
    addresses.into_iter().all(|ip| {
        let ip = canonical(ip);
        // The development override only applies to an exact loopback origin
        // whose resolution remains entirely on loopback.
        let address_allowed = if exact_loopback {
            ip.is_loopback()
        } else {
            is_public(ip)
        };
        address_allowed
            && !policy.deny.iter().any(|rule| origin.matches(rule, ip))
            && (policy.default_action == EgressDefaultAction::Allow
                || policy.allow.iter().any(|rule| origin.matches(rule, ip)))
    })
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(|| ip.into(), IpAddr::V4),
        ip => ip,
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&first)
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002 | 0x3fff, _)
                )
        }
    }
}

pub(super) fn parse_test_origins(value: &str) -> Option<Vec<Origin>> {
    if value.trim().is_empty() {
        return Some(Vec::new());
    }
    value
        .split(',')
        .map(|entry| Origin::test_origin(entry.trim()))
        .collect()
}

pub(super) fn valid_upgrade(value: &[u8]) -> bool {
    value.eq_ignore_ascii_case(b"websocket")
}

pub(super) fn parse_header_name(value: &str) -> Option<http::HeaderName> {
    http::HeaderName::from_str(value.trim()).ok()
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
