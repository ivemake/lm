use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    context::Context,
    error::{Error, Result},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    Openai,
    Codex,
}

impl Provider {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "openai" => Ok(Self::Openai),
            "codex" | "codex-oauth" => Ok(Self::Codex),
            _ => Err(Error::Message(format!(
                "unsupported provider {value:?}; expected `openai` or `codex`"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Codex => "codex",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,
}

#[derive(Clone, Debug)]
pub struct EffectiveConfig {
    pub model: Option<String>,
    pub provider: Provider,
}

#[derive(Clone, Debug)]
pub struct ConfigPaths {
    pub global: PathBuf,
}

impl ConfigPaths {
    pub fn from_env() -> Result<Self> {
        let global = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(path) if Path::new(&path).is_absolute() => {
                PathBuf::from(path).join("lm/config.toml")
            }
            _ => {
                let home = std::env::var_os("HOME").ok_or_else(|| {
                    Error::Message("neither XDG_CONFIG_HOME nor HOME is set".into())
                })?;
                PathBuf::from(home).join(".config/lm/config.toml")
            }
        };
        Ok(Self { global })
    }
}

pub fn load(path: &Path) -> Result<Config> {
    match std::fs::read_to_string(path) {
        Ok(value) if value.trim().is_empty() => Ok(Config::default()),
        Ok(value) => toml::from_str(&value).map_err(|source| Error::InvalidConfig {
            path: path.to_path_buf(),
            source,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(Error::io("read", path, error)),
    }
}

pub fn effective(paths: &ConfigPaths, context: Option<&Context>) -> Result<EffectiveConfig> {
    let global = load(&paths.global)?;
    let local = match context {
        Some(context) => load(&context.config_path())?,
        None => Config::default(),
    };

    Ok(EffectiveConfig {
        model: local.model.or(global.model),
        provider: local.provider.or(global.provider).unwrap_or_default(),
    })
}

pub fn scope_config(
    paths: &ConfigPaths,
    context: Option<&Context>,
    global: bool,
) -> Result<(PathBuf, Config)> {
    let path = if global {
        paths.global.clone()
    } else {
        context.ok_or(Error::NoContext)?.config_path()
    };
    let config = load(&path)?;
    Ok((path, config))
}

pub fn get(
    paths: &ConfigPaths,
    context: Option<&Context>,
    global: bool,
    key: &str,
) -> Result<String> {
    if global {
        let config = load(&paths.global)?;
        return value(&config, key)?.ok_or_else(|| {
            Error::Message(format!("configuration key {key:?} is not set globally"))
        });
    }

    let config = effective(paths, context)?;
    match key {
        "model" => config.model.ok_or(Error::ModelNotConfigured),
        "provider" => Ok(config.provider.as_str().to_owned()),
        _ => Err(unknown_key(key)),
    }
}

fn value(config: &Config, key: &str) -> Result<Option<String>> {
    match key {
        "model" => Ok(config.model.clone()),
        "provider" => Ok(config.provider.map(|provider| provider.as_str().to_owned())),
        _ => Err(unknown_key(key)),
    }
}

pub fn set(config: &mut Config, key: &str, raw_value: &str) -> Result<()> {
    let value = raw_value.trim();
    if value.is_empty() {
        return Err(Error::Message(format!(
            "configuration value for {key:?} cannot be empty"
        )));
    }

    match key {
        "model" => config.model = Some(value.to_owned()),
        "provider" => config.provider = Some(Provider::parse(value)?),
        _ => return Err(unknown_key(key)),
    }
    Ok(())
}

fn unknown_key(key: &str) -> Error {
    Error::Message(format!(
        "unknown configuration key {key:?}; expected `model` or `provider`"
    ))
}

pub fn save(path: &Path, config: &Config) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Message(format!("invalid configuration path {}", path.display())))?;
    std::fs::create_dir_all(parent).map_err(|error| Error::io("create", parent, error))?;

    let encoded = toml::to_string_pretty(config)
        .map_err(|error| Error::Message(format!("serialize configuration: {error}")))?;
    let temporary = parent.join(format!(".config.{}.tmp", Uuid::new_v4()));
    let result = (|| {
        std::fs::write(&temporary, encoded.as_bytes())
            .map_err(|error| Error::io("write", &temporary, error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| Error::io("set permissions on", &temporary, error))?;
        }
        let file = std::fs::File::open(&temporary)
            .map_err(|error| Error::io("open", &temporary, error))?;
        file.sync_all()
            .map_err(|error| Error::io("flush", &temporary, error))?;
        std::fs::rename(&temporary, path).map_err(|error| Error::io("replace", path, error))?;
        if let Ok(directory) = std::fs::File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_values_override_global_per_key() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let paths = ConfigPaths {
            global: temp.path().join("global.toml"),
        };
        save(
            &paths.global,
            &Config {
                model: Some("global-model".into()),
                provider: Some(Provider::Codex),
            },
        )
        .unwrap();
        let context = Context::at(temp.path().join("project"));
        std::fs::create_dir_all(&context.lm_dir).unwrap();
        save(
            &context.config_path(),
            &Config {
                model: Some("local-model".into()),
                provider: None,
            },
        )
        .unwrap();

        let merged = effective(&paths, Some(&context)).unwrap();
        assert_eq!(merged.model.as_deref(), Some("local-model"));
        assert_eq!(merged.provider, Provider::Codex);
    }
}
