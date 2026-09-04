use microsandbox::NetworkPolicy;

use crate::config::parse_network_allow_rule;

pub(crate) fn network_policy(rules: &[String]) -> Result<NetworkPolicy, String> {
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
    builder.build().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use microsandbox::NetworkAction;

    #[test]
    fn policy_is_deny_by_default() {
        let policy = network_policy(&["example.com:443".into()]).unwrap();
        assert_eq!(policy.default_egress, NetworkAction::Deny);
        assert_eq!(policy.default_ingress, NetworkAction::Deny);
        assert_eq!(policy.rules.len(), 1);
    }

    #[test]
    fn wildcard_denies_apex_before_allowing_suffix() {
        let policy = network_policy(&["*.example.com:443".into()]).unwrap();
        assert_eq!(policy.rules.len(), 2);
        assert_eq!(policy.rules[0].action, NetworkAction::Deny);
        assert_eq!(policy.rules[1].action, NetworkAction::Allow);
    }
}
