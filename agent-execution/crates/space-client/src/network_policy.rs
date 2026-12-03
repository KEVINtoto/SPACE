//! Native wire model for the policy stored by SPACE and applied by its network gateway.

use std::net::IpAddr;

use ipnet::IpNet;
use serde::{Deserialize, Deserializer, Serialize, de};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NetworkPolicyV1 {
    #[serde(default)]
    pub version: NetworkPolicyVersion,
    pub egress: EgressPolicyV1,
    #[serde(default, skip_serializing_if = "TlsInterception::is_off")]
    pub tls_interception: TlsInterception,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_credential_rules: Vec<NetworkCredentialRuleV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tls_interception_exemptions: Vec<EgressDestinationV1>,
}

impl NetworkPolicyV1 {
    pub fn deny_all() -> Self {
        Self {
            version: NetworkPolicyVersion::V1,
            egress: EgressPolicyV1 {
                default_action: EgressDefaultAction::Deny,
                allow: Vec::new(),
                deny: Vec::new(),
            },
            tls_interception: TlsInterception::Off,
            network_credential_rules: Vec::new(),
            tls_interception_exemptions: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicyVersion {
    #[default]
    V1,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressPolicyV1 {
    pub default_action: EgressDefaultAction,
    #[serde(default)]
    pub allow: Vec<EgressDestinationV1>,
    #[serde(default)]
    pub deny: Vec<EgressDestinationV1>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressDefaultAction {
    Allow,
    Deny,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressDestinationV1 {
    Ip(IpAddr),
    Cidr(IpNet),
    Domain(#[serde(deserialize_with = "domain")] String),
    WildcardDomain(#[serde(deserialize_with = "wildcard")] String),
}

fn domain<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    normalize_domain(&String::deserialize(de)?).ok_or_else(|| de::Error::custom("invalid domain"))
}

fn wildcard<'de, D: Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let input = String::deserialize(de)?;
    input
        .strip_prefix("*.")
        .and_then(normalize_domain)
        .map(|suffix| format!("*.{suffix}"))
        .ok_or_else(|| de::Error::custom("invalid wildcard domain"))
}

fn normalize_domain(value: &str) -> Option<String> {
    let name = value.trim().trim_end_matches('.').to_ascii_lowercase();
    let valid = name.len() <= 253
        && name.contains('.')
        && name.split('.').all(|label| {
            let bytes = label.as_bytes();
            bytes.len() <= 63
                && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        });
    valid.then_some(name)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsInterception {
    #[default]
    Off,
    On,
}

impl TlsInterception {
    fn is_off(&self) -> bool {
        *self == Self::Off
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkCredentialRuleV1 {
    pub rule_id: String,
    pub destination: NetworkCredentialDestinationV1,
    pub credential_header_bindings: Vec<CredentialHeaderBindingV1>,
    pub supported_http_methods: Vec<NetworkCredentialHttpMethodV1>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkCredentialDestinationV1 {
    #[serde(deserialize_with = "domain")]
    pub exact_host: String,
    #[serde(default = "https_port", skip_serializing_if = "is_https_port")]
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
}

const fn https_port() -> u16 {
    443
}
const fn is_https_port(port: &u16) -> bool {
    *port == https_port()
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialHeaderBindingV1 {
    pub header_name: String,
    pub credential_reference_id: Uuid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum NetworkCredentialHttpMethodV1 {
    Get,
    Post,
    Head,
}
