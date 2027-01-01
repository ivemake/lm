use std::collections::{BTreeMap, BTreeSet};

use lm_core::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{EffectiveConfig, NetworkMode, validate_dns_name};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SecretConfig {
    pub env: Option<String>,
    pub allow: Vec<String>,
    pub headers: Option<Vec<String>>,
}

impl SecretConfig {
    pub fn env_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.env.as_deref().unwrap_or(name)
    }
}

fn valid_identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

pub(super) fn validate(definitions: &BTreeMap<String, SecretConfig>) -> Result<()> {
    for (name, config) in definitions {
        if !valid_identifier(name) {
            return Err(Error::Message(format!("invalid secret name {name:?}")));
        }
        if let Some(env) = &config.env
            && !valid_identifier(env)
        {
            return Err(Error::Message(format!(
                "secret {name}: invalid environment variable name {env:?}"
            )));
        }
        let invalid = |field| Error::Message(format!("secret {name}: invalid {field}"));
        if config.allow.is_empty()
            || config.allow.iter().any(|host| {
                validate_dns_name(host).is_err() || host.parse::<std::net::IpAddr>().is_ok()
            })
        {
            return Err(invalid("allow list (expected exact DNS hostnames)"));
        }
        if let Some(fields) = &config.headers {
            let mut seen = BTreeSet::new();
            if fields.is_empty()
                || fields.iter().any(|field| {
                    http::HeaderName::from_bytes(field.as_bytes()).is_err()
                        || !seen.insert(field.to_ascii_lowercase())
                })
            {
                return Err(invalid("HTTP headers"));
            }
        }
    }
    Ok(())
}

#[derive(Default)]
pub struct SecretGrants(Vec<(String, SecretConfig)>);

impl SecretGrants {
    /// Resolved environment variables and their grant policies.
    pub fn entries(&self) -> &[(String, SecretConfig)] {
        &self.0
    }

    pub fn check_network(&self, sandbox: &super::EffectiveSandboxConfig) -> Result<()> {
        if !self.0.is_empty()
            && (sandbox.network == NetworkMode::None
                || (sandbox.network == NetworkMode::Allowlist
                    && sandbox.network_allowlist.is_empty()))
        {
            return Err(Error::Sandbox(
                "secret grants require outbound networking".into(),
            ));
        }
        Ok(())
    }
}

impl EffectiveConfig {
    pub fn grants(&self, names: &[String]) -> Result<SecretGrants> {
        let mut by_env = BTreeMap::new();
        let mut grants = SecretGrants::default();
        for name in names {
            let definition = self
                .secrets
                .get(name)
                .ok_or_else(|| Error::Message(format!("unknown secret {name:?}")))?;
            let env = definition.env_name(name);
            if let Some(previous) = by_env.insert(env, name) {
                if previous != name {
                    return Err(Error::Message(format!(
                        "secrets {previous} and {name} both use environment variable {env}"
                    )));
                }
                return Err(Error::Message(format!("duplicate secret grant {name}")));
            }
            grants.0.push((env.to_owned(), definition.clone()));
        }
        grants.check_network(&self.sandbox)?;
        Ok(grants)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, LocalConfig, ProjectConfig};

    #[test]
    fn only_global_config_can_define_destinations_and_commands_are_rejected() {
        let config = "[secrets.TOKEN]\nallow=['host.test']";
        assert!(toml::from_str::<Config>(config).is_ok());
        assert!(toml::from_str::<LocalConfig>(config).is_err());
        assert!(toml::from_str::<ProjectConfig>(config).is_err());
        assert!(toml::from_str::<Config>(&format!("{config}\ncommand=['helper']")).is_err());
    }

    #[test]
    fn reject_invalid_secret_fields() {
        let valid = SecretConfig {
            env: None,
            allow: vec!["api.example.com".into()],
            headers: None,
        };
        let check =
            |name: &str, cfg: SecretConfig| validate(&BTreeMap::from([(name.to_owned(), cfg)]));
        assert!(check("_A1", valid.clone()).is_ok());
        for name in ["", "1VAR", "A-B", "é"] {
            assert!(check(name, valid.clone()).is_err());
            assert!(
                check(
                    "github",
                    SecretConfig {
                        env: Some(name.into()),
                        ..valid.clone()
                    }
                )
                .is_err()
            );
        }
        for host in [
            "*.example.com",
            "http://host",
            "host/path",
            "host:443",
            "127.0.0.1",
            "bad..test",
            "-a",
            "",
        ] {
            assert!(
                check(
                    "A",
                    SecretConfig {
                        allow: vec![host.into()],
                        ..valid.clone()
                    }
                )
                .is_err()
            );
        }
        assert!(
            check(
                "A",
                SecretConfig {
                    allow: vec![],
                    ..valid.clone()
                }
            )
            .is_err()
        );
        for headers in [
            vec![],
            vec!["bad:".into()],
            vec!["X Foo".into()],
            vec!["X".into(), "x".into()],
        ] {
            assert!(
                check(
                    "A",
                    SecretConfig {
                        headers: Some(headers),
                        ..valid.clone()
                    }
                )
                .is_err()
            );
        }
    }
}
