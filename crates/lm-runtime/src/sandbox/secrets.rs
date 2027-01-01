use lm_state::config::SecretGrants;
use microsandbox::sandbox::{SandboxBuilder, SecretSource};

pub(super) fn configure(mut builder: SandboxBuilder, grants: &SecretGrants) -> SandboxBuilder {
    for (name, config) in grants.entries() {
        builder = builder.secret(|secret| {
            let mut secret = secret
                .env(name)
                // Microsandbox replaces substrings. '$' cannot occur in a name,
                // so a shorter grant can never match part of a longer one.
                .placeholder(format!("$LM_{name}$"))
                .source(SecretSource::env(name))
                .require_tls_identity(true)
                .substitute_in_query(false)
                .substitute_in_body(false);
            for host in &config.allow {
                secret = secret.allow(host);
            }
            match &config.headers {
                Some(fields) => secret.substitute_in_header_fields(fields),
                None => secret.substitute_in_header_fields(["Authorization"]),
            }
        });
    }
    builder
}

#[cfg(test)]
mod tests {
    use super::*;
    use lm_state::config::{ConfigPaths, effective};

    #[tokio::test]
    async fn only_granted_environment_references_reach_the_sandbox() {
        let home = tempfile::tempdir().unwrap();
        let paths = ConfigPaths {
            global: home.path().join("config.toml"),
        };
        std::fs::write(
            &paths.global,
            r#"
[sandbox]
network = "public"
[secrets.TOKEN]
allow = ["example.com"]
[secrets.admin_api]
env = "TOKEN_ADMIN"
allow = ["admin.example.com"]
headers = ["X-Key"]
[secrets.SKIP]
allow = ["example.com"]
"#,
        )
        .unwrap();
        let config = effective(&paths, None).unwrap();
        let grants = config
            .grants(&["TOKEN".into(), "admin_api".into()])
            .unwrap();
        let builder = SandboxBuilder::new("secret-test").image("alpine");
        let built = configure(builder, &grants).build().await.unwrap();
        let entries = built.spec.network.secrets.unwrap().secrets;
        assert_eq!(entries.len(), 2);
        for (entry, (name, header)) in entries
            .iter()
            .zip([("TOKEN", "Authorization"), ("TOKEN_ADMIN", "X-Key")])
        {
            assert_eq!(entry.env_var, name);
            assert_eq!(entry.source, Some(SecretSource::env(name)));
            assert!(entry.value.is_empty());
            assert_eq!(entry.placeholder, format!("$LM_{name}$"));
            assert!(entry.require_tls_identity);
            assert_eq!(entry.substitution.header_fields, [header]);
            assert!(!entry.substitution.query && !entry.substitution.body);
        }
    }
}
