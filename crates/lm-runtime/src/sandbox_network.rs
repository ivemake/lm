use microsandbox::NetworkPolicy;

use lm_core::PortMapping;
use lm_state::config::parse_network_allow_rule;

pub(crate) fn network_policy(
    rules: &[String],
    ports: &[PortMapping],
) -> Result<NetworkPolicy, String> {
    let parsed = rules
        .iter()
        .map(|rule| parse_network_allow_rule(rule))
        .collect::<Result<Vec<_>, _>>()?;
    let mut builder = NetworkPolicy::builder().default_deny();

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
    builder.build().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use microsandbox::NetworkAction;

    #[test]
    fn published_ports_only_add_loopback_tcp_ingress() {
        let ports = [PortMapping {
            host: 8080,
            guest: 3000,
        }];
        for rules in [vec![], vec!["example.com:443".into()]] {
            let baseline = network_policy(&rules, &[]).unwrap();
            let policy = network_policy(&rules, &ports).unwrap();
            assert_eq!(policy.default_egress, NetworkAction::Deny);
            assert_eq!(policy.default_ingress, NetworkAction::Deny);
            assert_eq!(policy.rules.len(), baseline.rules.len() + 1);
            assert_eq!(
                serde_json::to_value(&policy.rules[..baseline.rules.len()]).unwrap(),
                serde_json::to_value(&baseline.rules).unwrap()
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
        let policy = network_policy(&["example.com:443".into()], &[]).unwrap();
        assert_eq!(policy.default_egress, NetworkAction::Deny);
        assert_eq!(policy.default_ingress, NetworkAction::Deny);
        assert_eq!(policy.rules.len(), 1);
    }

    #[test]
    fn wildcard_denies_apex_before_allowing_suffix() {
        let policy = network_policy(&["*.example.com:443".into()], &[]).unwrap();
        assert_eq!(policy.rules.len(), 2);
        assert_eq!(policy.rules[0].action, NetworkAction::Deny);
        assert_eq!(policy.rules[1].action, NetworkAction::Allow);
    }
}
