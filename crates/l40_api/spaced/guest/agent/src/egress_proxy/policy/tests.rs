use std::{net::IpAddr, str::FromStr};

use http::{Method, Uri};
use pplx_space_net_common::{
    DomainName, EgressDefaultAction, EgressDestinationV1, EgressPolicyV1, WildcardDomainName,
};

use super::{Origin, allowed};

#[test]
fn deny_all_rejects_public_destinations() {
    let policy = pplx_space_net_common::NetworkPolicy::deny_all();
    let origin = Origin::request(
        &Method::GET,
        &"http://example.test/".parse::<Uri>().unwrap(),
    )
    .unwrap();
    assert!(!allowed(
        &policy.egress,
        &origin,
        ["8.8.8.8".parse().unwrap()],
        false
    ));
}

#[test]
fn a_domain_allow_requires_every_pinned_address_to_pass_hard_guards_and_deny_rules() {
    let policy = EgressPolicyV1 {
        default_action: EgressDefaultAction::Deny,
        allow: vec![
            EgressDestinationV1::Domain(DomainName::from_str("example.wildcard.domain").unwrap()),
            EgressDestinationV1::WildcardDomain(
                WildcardDomainName::from_str("*.example.test").unwrap(),
            ),
        ],
        deny: vec![EgressDestinationV1::Ip([1, 1, 1, 1].into())],
        forward_rules: vec![],
    };
    let origin = Origin::request(
        &Method::GET,
        &"http://cdn.example.test/path".parse::<Uri>().unwrap(),
    )
    .unwrap();
    let addresses = |raw: &[&str]| {
        raw.iter()
            .map(|ip| ip.parse::<IpAddr>().unwrap())
            .collect::<Vec<_>>()
    };
    assert!(allowed(
        &policy,
        &origin,
        addresses(&["8.8.8.8", "2606:4700:4700::1111"]),
        false
    ));
    for blocked in [
        "1.1.1.1",
        "10.20.30.40",
        "169.254.169.254",
        "100.100.100.200",
        "::ffff:127.0.0.1",
        "fe80::1",
        "fc00::1",
        "64:ff9b::a00:1",
    ] {
        assert!(
            !allowed(&policy, &origin, addresses(&["8.8.8.8", blocked]), false),
            "accepted {blocked}"
        );
    }
    let lookalike = Origin::request(
        &Method::GET,
        &"http://cdn.example.test.invalid/path"
            .parse::<Uri>()
            .unwrap(),
    )
    .unwrap();
    assert!(!allowed(
        &policy,
        &lookalike,
        addresses(&["8.8.8.8"]),
        false
    ));
}
