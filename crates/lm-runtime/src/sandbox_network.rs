use microsandbox::NetworkPolicy;

use lm_core::PortMapping;
use lm_state::config::{NetworkMode, parse_network_allow_rule};

pub(crate) fn network_policy(
    mode: NetworkMode,
    rules: &[String],
    ports: &[PortMapping],
) -> Result<Option<NetworkPolicy>, String> {
    let rules = match mode {
        NetworkMode::Allowlist => rules,
        NetworkMode::Public | NetworkMode::None => &[],
    };
    if mode != NetworkMode::Public && rules.is_empty() && ports.is_empty() {
        return Ok(None);
    }
    let parsed = rules
        .iter()
        .map(|rule| parse_network_allow_rule(rule))
        .collect::<Result<Vec<_>, _>>()?;
    let mut builder = NetworkPolicy::builder().default_deny();

    if mode == NetworkMode::Public {
        // Public IP rules cannot match unresolved names. Open only the
        // gateway DNS forwarder in addition to public TCP destinations.
        builder = builder
            .egress(|e| e.tcp().allow_public())
            .egress(|e| e.udp().tcp().port(53).allow_host());
    }

    // Exact rules precede wildcard apex-deny rules so an explicitly listed
    // apex can still be allowed alongside a wildcard for its subdomains.
    for rule in parsed.iter().filter(|rule| !rule.wildcard) {
        builder = builder.egress(|egress| {
            egress.tcp();
            if let Some(port) = rule.port {
                egress.port(port);
            }
            if rule.is_ip {
                egress.allow().ip(rule.host.clone())
            } else {
                egress.allow().domain(rule.host.clone())
            }
        });
    }
    for rule in parsed.iter().filter(|rule| rule.wildcard) {
        builder = builder.egress(|egress| {
            egress.tcp();
            if let Some(port) = rule.port {
                egress.port(port);
            }
            egress.deny().domain(rule.host.clone())
        });
        builder = builder.egress(|egress| {
            egress.tcp();
            if let Some(port) = rule.port {
                egress.port(port);
            }
            egress.allow().domain_suffix(rule.host.clone())
        });
    }
    // Published connections are evaluated against the host peer address and
    // guest destination port. Do not grant any additional outbound access.
    for port in ports {
        builder = builder.ingress(|ingress| ingress.tcp().port(port.guest).allow().ip("127.0.0.1"));
    }
    builder.build().map(Some).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use microsandbox::NetworkAction;

    #[test]
    fn disable_network_without_egress_or_published_ports() {
        assert!(
            network_policy(NetworkMode::Allowlist, &[], &[])
                .unwrap()
                .is_none()
        );
        assert!(
            network_policy(NetworkMode::None, &["example.com".into()], &[])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn public_allows_only_public_tcp_and_gateway_dns() {
        use serde_json::{json, to_value};
        let policy = network_policy(NetworkMode::Public, &["10.0.0.1".into()], &[])
            .unwrap()
            .unwrap();
        assert_eq!(policy.default_egress, NetworkAction::Deny);
        assert_eq!(policy.default_ingress, NetworkAction::Deny);
        assert_eq!(policy.rules.len(), 2);
        for rule in &policy.rules {
            assert_eq!(rule.action, NetworkAction::Allow);
            assert_eq!(to_value(rule.direction).unwrap(), "egress");
        }
        let public = &policy.rules[0];
        assert_eq!(
            to_value(&public.destination).unwrap(),
            json!({"group":"public"})
        );
        assert_eq!(to_value(&public.protocols).unwrap(), json!(["tcp"]));
        assert!(public.ports.is_empty());
        let dns = &policy.rules[1];
        assert_eq!(to_value(&dns.destination).unwrap(), json!({"group":"host"}));
        assert_eq!(to_value(&dns.protocols).unwrap(), json!(["udp", "tcp"]));
        assert_eq!(dns.ports.len(), 1);
        assert_eq!((dns.ports[0].start, dns.ports[0].end), (53, 53));
    }

    #[test]
    fn published_ports_only_add_loopback_tcp_ingress() {
        let ports = [PortMapping {
            host: 8080,
            guest: 3000,
        }];
        for (mode, rules) in [
            (NetworkMode::Allowlist, vec![]),
            (NetworkMode::Allowlist, vec!["example.com:443".into()]),
            (NetworkMode::None, vec!["example.com:443".into()]),
            (NetworkMode::Public, vec![]),
        ] {
            let baseline = network_policy(mode, &rules, &[])
                .unwrap()
                .map(|policy| policy.rules)
                .unwrap_or_default();
            let policy = network_policy(mode, &rules, &ports).unwrap().unwrap();
            assert_eq!(policy.default_egress, NetworkAction::Deny);
            assert_eq!(policy.default_ingress, NetworkAction::Deny);
            assert_eq!(policy.rules.len(), baseline.len() + 1);
            assert_eq!(
                serde_json::to_value(&policy.rules[..baseline.len()]).unwrap(),
                serde_json::to_value(&baseline).unwrap()
            );
            let rule = policy.rules.last().unwrap();
            assert_eq!(serde_json::to_value(rule.direction).unwrap(), "ingress");
            assert_eq!(
                serde_json::to_value(&rule.protocols).unwrap(),
                serde_json::json!(["tcp"])
            );
            assert_eq!(rule.ports.len(), 1);
            assert_eq!(rule.ports[0].start, 3000);
            assert_eq!(rule.ports[0].end, 3000);
            assert_eq!(rule.action, NetworkAction::Allow);
            assert!(
                serde_json::to_string(&rule.destination)
                    .unwrap()
                    .contains("127.0.0.1")
            );
        }
    }

    #[test]
    fn policy_is_deny_by_default() {
        let policy = network_policy(NetworkMode::Allowlist, &["example.com:443".into()], &[])
            .unwrap()
            .unwrap();
        assert_eq!(policy.default_egress, NetworkAction::Deny);
        assert_eq!(policy.default_ingress, NetworkAction::Deny);
        assert_eq!(policy.rules.len(), 1);
    }

    #[test]
    fn wildcard_denies_apex_before_allowing_suffix() {
        let policy = network_policy(NetworkMode::Allowlist, &["*.example.com:443".into()], &[])
            .unwrap()
            .unwrap();
        assert_eq!(policy.rules.len(), 2);
        assert_eq!(policy.rules[0].action, NetworkAction::Deny);
        assert_eq!(policy.rules[1].action, NetworkAction::Allow);
    }
}
